//! 两个独立 Provider 池共用一条真实上游连接，验证原连接委托与结果未知边界

use super::*;
use gateway_core::engine::response_control::ResponseControl;
use gateway_core::upstream::{
    ProxySocketBudget, ProxySocketLease, SocketDirectory, SocketLink, SocketOwner,
    SocketRegistration, SocketRelayPort,
};
use std::sync::atomic::AtomicBool;
use tokio::sync::mpsc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Release {
    Superseded,
    Revoke,
}

struct Registration {
    releases: mpsc::UnboundedSender<Release>,
    release: Release,
}

impl SocketRegistration for Registration {
    fn superseded(mut self: Box<Self>) {
        self.release = Release::Superseded;
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        let _ = self.releases.send(self.release);
    }
}

struct Relay {
    name: &'static str,
    owner: Option<Arc<CodexWebSocketPool>>,
    lose_ack: Arc<AtomicBool>,
    releases: mpsc::UnboundedSender<Release>,
}

#[async_trait::async_trait]
impl SocketDirectory for Relay {
    async fn set_gateway_address(
        &self,
        _: &str,
        _: Option<std::net::SocketAddr>,
    ) -> io::Result<()> {
        unreachable!()
    }
    async fn gateway_address(&self, _: &str) -> Option<std::net::SocketAddr> {
        unreachable!()
    }
    async fn publish(&self, _: &str, _: &str) -> io::Result<Box<dyn SocketRegistration>> {
        Ok(Box::new(Registration {
            releases: self.releases.clone(),
            release: Release::Revoke,
        }))
    }
    async fn authorize(&self, _: &str, _: &str) -> io::Result<()> {
        unreachable!()
    }
    async fn redeem(&self, _: &str, _: &str, _: &str, _: &str) -> io::Result<()> {
        unreachable!()
    }
}

#[async_trait::async_trait]
impl ProxySocketBudget for Relay {
    async fn acquire_proxy(
        &self,
        _: &str,
        _: usize,
    ) -> io::Result<Option<Box<dyn ProxySocketLease>>> {
        unreachable!()
    }
}

#[async_trait::async_trait]
impl SocketRelayPort for Relay {
    fn instance_id(&self) -> &str {
        self.name
    }
    fn directory(&self) -> &dyn SocketDirectory {
        self
    }
    async fn open(
        &self,
        target: &str,
        _: &str,
        socket: &str,
        generation: &str,
        scope: Bytes,
    ) -> io::Result<SocketLink> {
        assert_eq!(target, "a");
        let owner = self.owner.clone().expect("only one hop");
        let (send, receive) = futures::channel::mpsc::channel(4);
        let (back, input) = futures::channel::mpsc::channel(4);
        let peer = SocketLink {
            send: Box::pin(back.sink_map_err(io::Error::other)),
            receive: receive.map(Ok).boxed(),
        };
        let socket = socket.to_owned();
        let generation = generation.to_owned();
        tokio::spawn(async move {
            SocketOwner::execute(&*owner, socket, generation, scope, peer).await
        });
        let lose_ack = self.lose_ack.load(Ordering::SeqCst);
        Ok(SocketLink {
            send: Box::pin(send.sink_map_err(io::Error::other)),
            receive: input
                .take_while(move |frame| {
                    futures::future::ready(!(lose_ack && frame.as_ref() == b"sent"))
                })
                .map(Ok)
                .boxed(),
        })
    }
}

fn gateway(
    store: &Arc<MemoryAccountStore>,
    base_url: &str,
    relay: Relay,
) -> (Arc<CodexProvider>, Arc<CodexWebSocketPool>) {
    let pool = Arc::new(CodexWebSocketPool::default().with_relay(Arc::new(relay)));
    let (provider, _, pool, _) = provider_with_socket_pool(
        store,
        (Arc::new(MemorySessionAffinity::default()), pool),
        base_url.to_owned(),
        Arc::new(TestLeaseCoordinator::default()),
        1,
        Arc::new(MemoryCooldownPort::new()),
        crate::support::runtime_policy(),
    );
    (provider, pool)
}

const COMMAND: &str = r#"{"type":"future.control","custom":"pass-through"}"#;
const ACK: &str = r#"{"type":"future.ack"}"#;
const ACCOUNT: &str = "acct_provider_contract";

async fn turn(
    provider: &Arc<CodexProvider>,
    state: &mut ProviderSessionState,
    index: usize,
    control: ResponseControl,
) -> Result<(), UpstreamSendState> {
    let mut body = json!({"model":"gpt-5.4","input":[{"role":"user","content":format!("turn {index}")}],"store":false});
    let previous = index.checked_sub(1).map(|i| format!("resp_delegate_{i}"));
    if let Some(id) = &previous {
        body["previous_response_id"] = json!(id);
    }
    let ctx = super::response_interrupt::interrupt_context(control, previous.as_deref())
        .with_continuation_attempt(if previous.is_some() {
            ContinuationAttempt::Native
        } else {
            ContinuationAttempt::None
        });
    let operation = Operation::Generate(
        GenerateRequest::from_protocol_payload(
            ProtocolPayload::json_object("openai", body.as_object().unwrap().clone())
                .unwrap()
                .with_context(Map::from_iter([
                    ("use_websocket".into(), json!(true)),
                    (
                        "downstream_websocket_connection_id".into(),
                        json!(format!("downstream-{index}")),
                    ),
                ])),
        )
        .with_provider_session_state(state.clone()),
    );
    let mut stream = provider
        .clone()
        .execute(planned_request("openai", operation), ctx)
        .await
        .map_err(|e| e.send_state())?;
    let mut updated = false;
    while let Some(event) = stream.next().await {
        let event = event.map_err(|e| e.send_state())?;
        if let Some(update) = event.session_update() {
            *state = update.clone();
            updated = true;
        }
    }
    assert!(updated);
    Ok(())
}

#[tokio::test]
async fn exact_handoff_preserves_deltas_and_stops_after_ambiguous_disconnect() {
    handoff(false).await;
}

#[tokio::test]
async fn api_key_relay_does_not_repeat_upload_when_the_receipt_is_lost() {
    handoff(true).await;
}

async fn handoff(lose_receipt: bool) {
    let store = Arc::new(MemoryAccountStore::default());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    if lose_receipt {
        store
            .seed_api_key(
                ACCOUNT,
                base.clone(),
                provider_openai::credential::ResponsesTransport::PreferWebsocket,
            )
            .await;
    } else {
        create_account(&store, ACCOUNT).await;
    }
    let lose_ack = Arc::new(AtomicBool::new(false));
    let (releases, mut released) = mpsc::unbounded_channel();
    let (a, pool) = gateway(
        &store,
        &base,
        Relay {
            name: "a",
            owner: None,
            lose_ack: lose_ack.clone(),
            releases: releases.clone(),
        },
    );
    let (b, _) = gateway(
        &store,
        &base,
        Relay {
            name: "b",
            owner: Some(pool),
            lose_ack: lose_ack.clone(),
            releases,
        },
    );
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = accept_codex_test_websocket(stream).await;
        for index in 0usize..4 {
            let msg = socket.next().await.unwrap().unwrap();
            let frame: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
            assert_eq!(frame["type"], "response.create");
            assert_eq!(
                frame.get("previous_response_id").cloned(),
                index
                    .checked_sub(1)
                    .map(|i| json!(format!("resp_delegate_{i}")))
            );
            assert_eq!(frame["input"].as_array().unwrap().len(), 1);
            assert!(
                frame["input"][0]
                    .to_string()
                    .contains(&format!("turn {index}"))
            );
            if index == 3 {
                if lose_receipt {
                    // 入口丢失回执后，持有者应停止上游工作
                    assert!(matches!(
                        socket.next().await,
                        None | Some(Err(_) | Ok(Message::Close(_)))
                    ));
                }
                break;
            }
            socket
                .send(Message::Text(
                    crate::transport::completed_websocket_response(
                        &format!("resp_delegate_{index}"),
                        2,
                        1,
                    )
                    .into(),
                ))
                .await
                .unwrap();
            if index == 1 {
                let request = socket.next().await.unwrap().unwrap();
                assert_eq!(request.to_text().unwrap(), COMMAND);
                socket.send(Message::Text(ACK.into())).await.unwrap();
            }
        }
        drop(socket);
        assert!(
            timeout(Duration::from_millis(200), listener.accept())
                .await
                .is_err()
        );
    });
    let mut state = ProviderSessionState::new(
        "openai",
        json!({
            "account_id":ACCOUNT,
            "conversation_id":"conversation-relay",
            "continuation_scope":"connection_local"
        })
        .as_object()
        .unwrap()
        .clone(),
    )
    .unwrap();
    timeout(Duration::from_secs(6), async {
        turn(&a, &mut state, 0, ResponseControl::default())
            .await
            .unwrap();
        if !lose_receipt {
            // OAuth 首次握手写回 Cookie 会推进凭据版本，不能使刚发布的连接失效
            let current = store
                .load_current_credential(&ProviderAccountId::new(ACCOUNT).unwrap())
                .await
                .unwrap();
            let updated = store
                .compare_and_swap_session_data(&current.account, current.credential)
                .await
                .unwrap()
                .unwrap();
            assert_ne!(current.account.revision(), updated.revision);
        }
        let mut stale = state.clone();
        let remote =
            ResponseControl::default().with_connection_cancellation(CancellationToken::new());
        turn(&b, &mut state, 1, remote.clone()).await.unwrap();
        assert_eq!(released.recv().await, Some(Release::Superseded));
        remote.send(COMMAND).await.unwrap();
        assert_eq!(remote.receive().await.unwrap(), ACK);
        assert_eq!(
            turn(&b, &mut stale, 1, ResponseControl::default()).await,
            Err(UpstreamSendState::NotSent)
        );
        turn(&a, &mut state, 2, ResponseControl::default())
            .await
            .unwrap();
        assert_eq!(released.recv().await, Some(Release::Superseded));
        assert!(remote.send(COMMAND).await.is_err());
        lose_ack.store(lose_receipt, Ordering::SeqCst);
        assert_eq!(
            turn(&b, &mut state, 3, ResponseControl::default()).await,
            Err(UpstreamSendState::Ambiguous)
        );
        assert_eq!(released.recv().await, Some(Release::Revoke));
        server.await.unwrap();
    })
    .await
    .expect("handoff must use the original socket");
}
