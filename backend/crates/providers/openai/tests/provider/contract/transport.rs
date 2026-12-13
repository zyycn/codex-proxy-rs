//! 验证 Responses 上游传输选择、压缩请求与 WS 连接约束

use super::*;

fn compaction_body() -> Value {
    json!({
        "model": "gpt-5.4", "stream": true, "store": false,
        "input": [{"role": "user", "content": "Summarize this conversation."}]
    })
}

fn request(body: Value, protocol_context: Map<String, Value>) -> GenerateRequest {
    GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object("openai", body.as_object().unwrap().clone())
            .unwrap()
            .with_context(protocol_context),
    )
}

#[tokio::test]
async fn siwc_selection_uses_effective_storage_before_leasing_an_http_account() {
    use provider_openai::credential::ResponsesTransport::{Http, PreferWebsocket};

    // SIWC 只支持连接内续接；同池 OAuth 仍可按显式 store=true 选择 HTTP
    for (persist, oauth, expected) in [
        (false, None, None),
        (true, None, None),
        (false, Some(Http), None),
        (true, Some(Http), Some("http_sse")),
        (true, Some(PreferWebsocket), Some("websocket")),
    ] {
        let store = Arc::new(MemoryAccountStore::default());
        store
            .seed_siwc_with_transport("acct_provider_contract", Http)
            .await;
        if let Some(transport) = oauth {
            create_account(&store, "acct_scope_new").await;
            store.set_oauth_transport("acct_scope_new", transport);
        }
        let mut body = compaction_body();
        body["store"] = json!(persist);
        let context_fields = Map::from_iter([(
            "downstream_websocket_connection_id".to_owned(),
            json!("ws_local"),
        )]);
        let result = provider(&store)
            .execute(
                planned_request("openai", Operation::Generate(request(body, context_fields))),
                context("req_siwc_ws", CancellationToken::new()),
            )
            .await;
        if let Some(transport) = expected {
            let stream = result.unwrap();
            assert_eq!(
                stream.metadata().provider_account_id().as_str(),
                "acct_scope_new"
            );
            assert_eq!(stream.metadata().transport().as_str(), transport);
        } else {
            let error = result.err().expect("no eligible WebSocket account");
            assert_eq!(error.send_state(), UpstreamSendState::NotSent);
            assert_eq!(
                gateway_core::error::GatewayError::from_provider(&error).client_error_code(),
                Some("websocket_account_unavailable")
            );
        }
    }
}

#[tokio::test]
async fn siwc_rejects_references_before_account_scoping_can_remove_them() {
    let store = Arc::new(MemoryAccountStore::default());
    store.seed_siwc("acct_provider_contract").await;
    for (key, value) in [
        ("conversation", json!("conv_id")),
        ("prompt", json!({"id":"pmpt_id"})),
        ("background", json!(true)),
    ] {
        let mut body = compaction_body();
        body[key] = value;
        let result = provider(&store)
            .execute(
                planned_request("openai", Operation::Generate(request(body, Map::new()))),
                context("req_siwc_reference", CancellationToken::new()),
            )
            .await;
        let Err(error) = result else {
            panic!("accepted unsupported {key}")
        };
        assert_eq!(error.send_state(), UpstreamSendState::NotSent);
        assert_eq!(error.kind(), ProviderErrorKind::InvalidRequest);
    }
}

#[tokio::test]
async fn siwc_ignores_unsent_middleware_headers_when_preparing_a_websocket() {
    let store = Arc::new(MemoryAccountStore::default());
    store.seed_siwc("acct_provider_contract").await;
    let stream = provider(&store)
        .execute(
            planned_request(
                "openai",
                Operation::Generate(request(compaction_body(), Map::new())),
            ),
            context_with_middleware(
                "req_siwc_ws_headers",
                Arc::new(RecordingMiddleware {
                    observed: Arc::default(),
                    replacement: ("service_tier".to_owned(), json!("priority")),
                    request_headers: vec![MiddlewareHeader::new(
                        "x-business-context",
                        Bytes::from_static(&[0x80]),
                    )],
                }),
                FastMode::Default,
            ),
        )
        .await
        .unwrap();
    assert_eq!(stream.metadata().transport().as_str(), "websocket");
}

#[tokio::test]
async fn siwc_selects_transport_before_removing_client_metadata() {
    let store = Arc::new(MemoryAccountStore::default());
    store.seed_siwc("acct_provider_contract").await;
    for (prefer_ws, expected) in [(None, "http_sse"), (Some(true), "websocket")] {
        let mut body = compaction_body();
        body["client_metadata"] =
            json!({"x-codex-turn-metadata":json!({"request_kind":"compaction"}).to_string()});
        let mut fields = Map::new();
        if let Some(ws) = prefer_ws {
            fields.insert("use_websocket".to_owned(), json!(ws));
        }
        // 只验证 Provider 选择的传输，不轮询会向固定上游发包的响应流
        let stream = provider(&store)
            .execute(
                planned_request("openai", Operation::Generate(request(body, fields))),
                context("req_siwc_compaction", CancellationToken::new()),
            )
            .await
            .unwrap();
        assert_eq!(stream.metadata().transport().as_str(), expected);
    }
}

#[tokio::test]
async fn http_compaction_preserves_http_and_account_policy() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .and(header("x-codex-turn-state", "compaction-routing-token"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(CAPTURE_COMPLETED_SSE, "text/event-stream"),
        )
        .expect(5)
        .mount(&upstream)
        .await;

    for case in [
        "header",
        "metadata",
        "trigger",
        "explicit_http",
        "account_http",
    ] {
        let mut body = compaction_body();
        let mut protocol_context =
            Map::from_iter([("turn_state".to_owned(), json!("compaction-routing-token"))]);
        let turn_metadata = json!({"request_kind": "compaction"}).to_string();
        match case {
            "header" => {
                protocol_context.insert("turn_metadata".to_owned(), json!(turn_metadata));
            }
            "metadata" => {
                body["client_metadata"] = json!({"x-codex-turn-metadata": turn_metadata});
            }
            _ => {
                body["input"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"type": "compaction_trigger"}));
                if case == "explicit_http" {
                    protocol_context.insert("use_websocket".to_owned(), json!(false));
                } else if case == "account_http" {
                    store.set_oauth_transport(
                        "acct_provider_contract",
                        provider_openai::credential::ResponsesTransport::Http,
                    );
                    protocol_context.insert("use_websocket".to_owned(), json!(true));
                }
            }
        }
        let provider = provider_with_base_url(&store, upstream.uri());
        timeout(Duration::from_secs(10), async {
            let mut stream = provider
                .execute(
                    planned_request(
                        "openai",
                        Operation::Generate(request(body, protocol_context)),
                    ),
                    context("req_compaction_http", CancellationToken::new()),
                )
                .await
                .unwrap();
            assert_eq!(stream.metadata().transport().as_str(), "http_sse", "{case}");
            let mut completed = false;
            while let Some(event) = stream.next().await {
                completed |= event
                    .unwrap()
                    .wire_event()
                    .is_some_and(|wire| wire.data()["type"] == "response.completed");
            }
            assert!(
                completed,
                "{case}: HTTP compaction must deliver a terminal event"
            );
        })
        .await
        .expect("HTTP compaction completes");
    }
    assert_eq!(
        upstream.received_requests().await.unwrap().len(),
        5,
        "no WS opening or replay"
    );
    upstream.verify().await;
}

#[tokio::test]
async fn compaction_preserves_websocket_requirements_and_explicit_preference() {
    for case in [
        "explicit_ws",
        "ws_frame",
        "ws_connection",
        "ws_chain",
        "warmup",
        "ordinary_turn",
    ] {
        let store = Arc::new(MemoryAccountStore::default());
        create_account(&store, "acct_provider_contract").await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = accept_codex_test_websocket(socket).await;
            let message = socket.next().await.unwrap().unwrap();
            let request: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
            socket.send(Message::text(json!({
                "type": "response.completed",
                "response": {"id": "resp_compaction", "model": "gpt-5.4", "status": "completed", "output": []}
            }).to_string())).await.unwrap();
            request
        });
        let mut body = compaction_body();
        body["input"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type": "compaction_trigger"}));
        let mut protocol_context = Map::new();
        match case {
            "explicit_ws" => {
                protocol_context.insert("use_websocket".to_owned(), json!(true));
            }
            "ws_frame" => {
                body["store"] = json!(true);
                protocol_context.insert("websocket_frame".to_owned(), json!(true));
            }
            "ws_connection" | "ws_chain" => {
                body["store"] = json!(case == "ws_connection");
                protocol_context.insert(
                    "downstream_websocket_connection_id".to_owned(),
                    json!("client-compaction-ws"),
                );
            }
            "warmup" => {
                body["generate"] = json!(false);
            }
            "ordinary_turn" => {
                // 历史中的压缩结果不是本次压缩触发，普通请求继续使用账号的 WS 优先策略
                body["input"] = json!([{"type": "compaction", "encrypted_content": "prior-compaction"},
                    {"role": "user", "content": "Continue."}]);
            }
            _ => unreachable!(),
        }
        // 测试 Provider 未安装会话身份服务，显式提供本地会话以满足 WS 连接池约束
        let request = request(body.clone(), protocol_context).with_provider_session_state(
            ProviderSessionState::new(
                "openai",
                Map::from_iter([
                    ("account_id".to_owned(), json!("acct_provider_contract")),
                    (
                        "conversation_id".to_owned(),
                        json!("compaction-transport-session"),
                    ),
                    ("continuation_scope".to_owned(), json!("persisted")),
                ]),
            )
            .unwrap(),
        );
        let provider = provider_with_base_url(&store, base_url);
        timeout(Duration::from_secs(10), async {
            let mut stream = Arc::clone(&provider)
                .execute(
                    planned_request("openai", Operation::Generate(request)),
                    context("req_compaction_ws", CancellationToken::new()),
                )
                .await
                .unwrap();
            assert_eq!(
                stream.metadata().transport().as_str(),
                "websocket",
                "{case}"
            );
            while let Some(event) = stream.next().await {
                event.unwrap_or_else(|error| panic!("{case}: {error:?}"));
            }
            let request = server.await.unwrap();
            assert_eq!(request["type"], "response.create", "{case}");
            assert_eq!(request["input"], body["input"], "{case}");
        })
        .await
        .expect("WS request completes");
    }
}

#[tokio::test]
async fn siwc_model_quota_blocks_only_the_rejected_model_even_after_probe_time() {
    use gateway_core::provider_ports::{
        ModelQuotaProbe, ProviderCooldownPort as _, ProviderCooldownScope, ProviderScopedCooldown,
    };
    let store = Arc::new(MemoryAccountStore::default());
    let account = store.seed_siwc("acct_provider_contract").await;
    let cooldowns = Arc::new(MemoryCooldownPort::new());
    let pending = ModelQuotaProbe::schedule(SystemTime::now() - Duration::from_secs(600), 0, None);
    cooldowns
        .put_scoped_if_later(
            ProviderScopedCooldown::new(
                account.id().clone(),
                account.revision(),
                ProviderCooldownScope::upstream_model(UpstreamModelId::new("gpt-5.4").unwrap()),
                SystemTime::UNIX_EPOCH,
            )
            .with_quota_probe(Some(pending)),
        )
        .await
        .unwrap();
    let (provider, _) = provider_with_cooldowns(&store, "http://127.0.0.1:1".to_owned(), cooldowns);
    let error = Arc::clone(&provider)
        .execute(
            planned_request("openai", generate_operation()),
            context("req_quota_waiting", CancellationToken::new()),
        )
        .await
        .err()
        .expect("model quota must block scheduling");
    assert_eq!(error.kind(), ProviderErrorKind::AccountPoolQuotaExhausted);
    // 只检查选号，不消费惰性网络流
    let other = provider
        .execute(
            planned_request_for_model("openai", generate_operation(), "gpt-5.5"),
            context("req_other_model", CancellationToken::new()),
        )
        .await
        .unwrap();
    drop(other);
}
