//! 验证 Responses 的 HTTP 连接复用、压缩请求传输选择与 WS 连接约束

use super::*;
use crate::transport::read_http_request_with_body;

#[tokio::test]
async fn denied_account_sends_neither_http_nor_websocket_opening() {
    let store = Arc::new(MemoryAccountStore::with_outbound_policy(|id| {
        assert_eq!(id.as_str(), "acct_provider_contract");
        false
    }));
    create_account(&store, "acct_provider_contract").await;
    let server = MockServer::start().await;
    let provider = provider_with_base_url(&store, server.uri());
    for operation in [http_generate_operation(), capacity_websocket_operation()] {
        let result = provider
            .clone()
            .execute(
                planned_request("openai", operation),
                context("req_egress_denied", CancellationToken::new()),
            )
            .await;
        let error = match result {
            Err(error) => error,
            Ok(mut stream) => super::precommit::stream_failure(&mut stream).await.1,
        };
        assert_eq!(error.kind(), ProviderErrorKind::NoEligibleAccount);
        assert_eq!(error.send_state(), UpstreamSendState::NotSent);
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

fn etag_provider(
    store: &Arc<MemoryAccountStore>,
    base_url: String,
) -> (Arc<CodexProvider>, Arc<CodexCredentialCatalogService>) {
    let (provider, _, _, catalog) = provider_and_quota_with_runtime_ports(
        store,
        Arc::new(MemorySessionAffinity::default()),
        base_url,
        Arc::new(TestLeaseCoordinator::default()),
        0,
        Arc::new(MemoryCooldownPort::new()),
        crate::support::runtime_policy(),
    );
    (provider, catalog)
}

const ETAG_ACCOUNT: &str = "acct_provider_contract";
const CATALOG_TAG: &str = r#""catalog-a""#;

async fn send_http_etag(
    provider: &Arc<CodexProvider>,
    server: &MockServer,
    tag: &'static str,
    full: bool,
) {
    let mut response = ResponseTemplate::new(200)
        .insert_header("x-model-etag", tag)
        .set_body_raw(CAPTURE_COMPLETED_SSE, "text/event-stream");
    if full {
        response = response.insert_header("x-models-etag", CATALOG_TAG);
    }
    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .respond_with(response)
        .up_to_n_times(1)
        .expect(1)
        .mount(server)
        .await;
    let mut stream = provider
        .clone()
        .execute(
            planned_request("openai", http_generate_operation()),
            context("req_http_etag", CancellationToken::new()),
        )
        .await
        .unwrap();
    let mut forwarded = false;
    while let Some(event) = stream.next().await {
        if let Some(observation) = event.unwrap().response_observation() {
            forwarded |= observation.client_headers().iter().any(|header| {
                header.name() == "x-model-etag" && header.value().as_ref() == tag.as_bytes()
            });
        }
    }
    assert!(forwarded);
}

#[tokio::test]
async fn http_model_etag_never_renews_a_catalog_or_overrides_its_etag() {
    use gateway_core::account::AccountCatalogObservation;
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, ETAG_ACCOUNT).await;
    let account = store.account(ETAG_ACCOUNT).unwrap();
    let row = json!({"models":[{"slug":"gpt-5.4","display_name":"Test","model_etag":"row-a"}]});
    let mut document = vec![0];
    serde_json::to_writer(&mut document, &row).unwrap();
    store
        .save_account_catalog(
            &AccountCatalogObservation {
                account_id: account.id().clone(),
                revision: account.revision(),
                plan: account.plan_type().map(str::to_owned),
                etag: Some(CATALOG_TAG.to_owned()),
                observed_at: SystemTime::now() - Duration::from_mins(61),
            },
            &document,
        )
        .await
        .unwrap();
    let server = MockServer::start().await;
    let (provider, catalog) = etag_provider(&store, server.uri());
    catalog.restore().await.unwrap();
    Mock::given(method("GET"))
        .and(path("/codex/models"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("etag", CATALOG_TAG)
                .set_body_json(row),
        )
        .expect(1)
        .mount(&server)
        .await;
    // 同一模型的版本匹配不能阻止过期刷新，目录版本匹配优先于同帧的单模型变化
    for (tag, full) in [("row-a", false), ("row-a", false), ("row-b", true)] {
        send_http_etag(&provider, &server, tag, full).await;
        catalog.refresh_catalogs().await.unwrap();
        server.verify().await;
    }
}

#[tokio::test]
async fn http_model_etag_coalesces_changes_during_account_backoff() {
    let store = Arc::new(MemoryAccountStore::default());
    for (id, tag) in [(ETAG_ACCOUNT, None), ("acct_other", Some("row-b"))] {
        create_account(&store, id).await;
        seed_account_catalog(
            &store,
            id,
            0,
            json!({"models":[
                {"slug":"gpt-5.4","display_name":"Test","model_etag":tag}
            ]}),
        )
        .await;
    }
    let server = MockServer::start().await;
    let (provider, catalog) = etag_provider(&store, server.uri());
    catalog.restore().await.unwrap();
    for (priority, response) in [
        (1, ResponseTemplate::new(503)),
        (
            2,
            ResponseTemplate::new(200).set_body_json(json!({"models":[
                {"slug":"gpt-5.4","display_name":"Updated","model_etag":"row-c"}
            ]})),
        ),
    ] {
        Mock::given(method("GET"))
            .and(path("/codex/models"))
            .and(header(
                "chatgpt-account-id",
                format!("chatgpt-{ETAG_ACCOUNT}"),
            ))
            .respond_with(response)
            .with_priority(priority)
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
    }
    send_http_etag(&provider, &server, "row-b", false).await;
    timeout(Duration::from_secs(1), catalog.wait_for_refresh())
        .await
        .unwrap();
    catalog.refresh_catalogs().await.unwrap();
    send_http_etag(&provider, &server, "row-c", false).await;
    catalog.refresh_catalogs().await.unwrap();
    tokio::time::pause();
    assert!(
        timeout(Duration::from_secs(59), catalog.wait_for_refresh())
            .await
            .is_err()
    );
    timeout(Duration::from_secs(2), catalog.wait_for_refresh())
        .await
        .unwrap();
    tokio::time::resume();
    catalog.refresh_catalogs().await.unwrap();
    server.verify().await;
    let saved = store
        .load_account_catalogs(&ProviderKind::new("openai").unwrap())
        .await
        .unwrap();
    assert!(
        saved
            .iter()
            .flat_map(|group| &group.accounts)
            .all(|row| row.etag.is_none())
    );
    let (provider, restored) = etag_provider(&store, server.uri());
    restored.restore().await.unwrap();
    send_http_etag(&provider, &server, "row-c", false).await;
    restored.refresh_catalogs().await.unwrap();
    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests
            .iter()
            .filter(|r| r.url.path() == "/codex/models")
            .count(),
        2
    );
}

#[tokio::test]
async fn websocket_etag_observes_only_codex_metadata_for_the_sent_model() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, ETAG_ACCOUNT).await;
    seed_account_catalog(
        &store,
        ETAG_ACCOUNT,
        0,
        json!({"models":[
            {"slug":"gpt-5.4","display_name":"Test","model_etag":"row-a"}
        ]}),
    )
    .await;
    for (kind, headers, refresh) in [
        ("response.metadata", json!({"x-model-etag":"row-b"}), false),
        (
            "codex.response.metadata",
            json!({"x-model-etag":["row-b"]}),
            false,
        ),
        (
            "codex.response.metadata",
            json!({"x-model-etag":"row-a"}),
            false,
        ),
        (
            "codex.response.metadata",
            json!({"X-Model-Etag":"row-b"}),
            true,
        ),
        (
            "codex.response.metadata",
            json!({"x-models-etag":"catalog-b"}),
            true,
        ),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (provider, catalog) =
            etag_provider(&store, format!("http://{}", listener.local_addr().unwrap()));
        catalog.restore().await.unwrap();
        let metadata = json!({"type":kind,"headers":headers});
        let upstream = async {
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = accept_codex_test_websocket(socket).await;
            let request = ws.next().await.unwrap().unwrap();
            let request: Value = serde_json::from_str(request.to_text().unwrap()).unwrap();
            assert_eq!(request["model"], "gpt-5.4");
            for event in [
                metadata.clone(),
                json!({"type":"response.completed","response":{"id":"resp_etag","model":"reported","status":"completed","output":[]}}),
            ] {
                ws.send(Message::Text(event.to_string().into()))
                    .await
                    .unwrap();
            }
        };
        let downstream = async {
            let operation = Operation::Generate(request(
                json!({"model":"public-alias","input":"hello"}),
                Map::from_iter([("use_websocket".to_owned(), json!(true))]),
            ));
            let mut stream = provider
                .execute(
                    planned_request("openai", operation),
                    context("req_ws_etag", CancellationToken::new()),
                )
                .await
                .unwrap();
            let mut forwarded = false;
            while let Some(event) = stream.next().await {
                if let Some(wire) = event.unwrap().wire_event() {
                    forwarded |= wire.data() == &metadata;
                }
            }
            assert!(forwarded);
        };
        timeout(Duration::from_secs(5), async {
            tokio::join!(upstream, downstream)
        })
        .await
        .unwrap();
        tokio::time::pause();
        assert_eq!(
            timeout(Duration::from_secs(1), catalog.wait_for_refresh())
                .await
                .is_ok(),
            refresh,
            "{metadata}"
        );
        tokio::time::resume();
    }
}

async fn receive_completed(provider: Arc<CodexProvider>, id: &str) {
    let mut stream = provider
        .execute(
            planned_request("openai", http_generate_operation()),
            context(id, CancellationToken::new()),
        )
        .await
        .unwrap();
    while let Some(event) = stream.next().await {
        let event = event.unwrap();
        if event
            .canonical_facts()
            .iter()
            .any(|fact| matches!(fact, GatewayEvent::Completed(_)))
        {
            assert_eq!(
                event.wire_event().unwrap().data()["x_extension"],
                "preserved"
            );
            return;
        }
    }
    panic!("missing completed response");
}

async fn chunked_upstream() -> (
    Arc<CodexProvider>,
    Arc<CodexCredentialQuotaService>,
    TcpListener,
) {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (provider, quota) = provider_and_quota_with_affinity_and_base_url_and_leases(
        &store,
        Arc::new(MemorySessionAffinity::default()),
        format!("http://{}", listener.local_addr().unwrap()),
        Arc::new(TestLeaseCoordinator::default()),
        0,
    );
    (provider, quota, listener)
}

#[tokio::test]
async fn http_stream_setup_deadline_covers_headers_and_incomplete_errors_without_replay() {
    for partial_error in [false, true] {
        let (provider, _quota, listener) = chunked_upstream().await;
        let mut stream = provider
            .execute(
                planned_request("openai", http_generate_operation()),
                context("req_http_setup", CancellationToken::new()),
            )
            .await
            .unwrap();
        let failure = async {
            let mut observation = None;
            while let Some(event) = stream.next().await {
                match event {
                    Ok(event) => {
                        if let Some(current) = event.response_observation() {
                            observation = Some(current.clone());
                        }
                    }
                    Err(error) => return (error, observation),
                }
            }
            panic!("expected HTTP stream setup timeout");
        };
        tokio::pin!(failure);
        let mut socket = tokio::select! {
            _ = &mut failure => panic!("request failed before upload"),
            socket = async {
                let (mut socket, _) = listener.accept().await.unwrap();
                read_http_request_with_body(&mut socket).await;
                socket
            } => socket,
        };
        tokio::time::pause();
        assert!(
            timeout(Duration::from_secs(240), &mut failure)
                .await
                .is_err()
        );
        if partial_error {
            socket
                .write_all(
                    concat!(
                        "HTTP/1.1 429 Too Many Requests\r\ncontent-length: 4096\r\n",
                        "x-request-id: req-stalled\r\nx-codex-turn-state: test-state\r\n",
                        "retry-after: 99\r\nconnection: close\r\n\r\n",
                        "{\"error\":{\"message\":\"synthetic-private",
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        }
        // 第 240 秒收到错误响应头后，正文只剩 60 秒，不重新计时
        assert!(
            timeout(Duration::from_secs(59), &mut failure)
                .await
                .is_err()
        );
        let (error, observation) = timeout(Duration::from_secs(2), failure)
            .await
            .expect("shared 300 second setup deadline");
        tokio::time::resume();

        assert_eq!(error.kind(), ProviderErrorKind::Timeout);
        assert_eq!(error.send_state(), UpstreamSendState::Ambiguous);
        assert!(!error.replay_is_safe());
        assert!(error.pre_delivery_retry().is_none());
        assert!(error.retry_after().is_none());
        assert!(error.client_visible_upstream_response().is_none());
        assert!(error.raw_upstream_error().is_none());
        let diagnostic = error.diagnostic().unwrap();
        assert_eq!(diagnostic.code(), Some("http_timeout"));
        assert_eq!(
            diagnostic.stage(),
            Some(if partial_error { "receive" } else { "exchange" })
        );
        assert!(!diagnostic.as_str().contains("synthetic-private"));
        let observation = observation.expect("HTTP transport observation");
        assert_eq!(error.upstream_status(), partial_error.then_some(429));
        assert_eq!(observation.status_code(), error.upstream_status());
        assert_eq!(
            error.upstream_request_id().map(|id| id.as_str()),
            partial_error.then_some("req-stalled")
        );
        assert_eq!(observation.request_id(), error.upstream_request_id());
        if partial_error {
            assert!(observation.client_headers().iter().any(|header| {
                header.name() == "x-codex-turn-state" && header.value().as_ref() == b"test-state"
            }));
        }
    }
}

async fn start_chunked_completion(socket: &mut TcpStream, encoding: Option<&str>) -> String {
    let request = read_http_request_with_body(socket).await;
    assert!(request.starts_with(b"POST /codex/responses HTTP/1.1"));
    let headers = concat!(
        "HTTP/1.1 200 OK\r\n",
        "Content-Type: text/event-stream\r\n",
        "Transfer-Encoding: chunked\r\n",
    );
    socket.write_all(headers.as_bytes()).await.unwrap();
    if let Some(encoding) = encoding {
        socket
            .write_all(format!("Content-Encoding: {encoding}\r\n").as_bytes())
            .await
            .unwrap();
    }
    socket.write_all(b"\r\n").await.unwrap();
    let response =
        json!({"id":"resp_chunked", "model":"gpt-5.4", "status":"completed", "output":[]});
    let created =
        json!({"type":"response.created","response":{"id":"resp_chunked","model":"gpt-5.4"}});
    let completed =
        json!({"type":"response.completed","response":response,"x_extension":"preserved"});
    format!("data: {created}\n\ndata: {completed}\n\n")
}

async fn write_chunked_completion(socket: &mut TcpStream) {
    let body = start_chunked_completion(socket, None).await;
    write_http_chunk(socket, &body).await;
}

async fn accept_chunked_response(listener: &TcpListener) -> TcpStream {
    let (mut socket, _) = listener.accept().await.unwrap();
    socket.set_nodelay(true).unwrap();
    write_chunked_completion(&mut socket).await;
    socket
}

async fn completed_before_final_chunk() -> (Arc<CodexProvider>, TcpListener, TcpStream) {
    let (provider, _, listener) = chunked_upstream().await;
    // 先交付完成事件并释放消费端，随后上游才会写入结束块
    let ((), socket) = timeout(Duration::from_secs(3), async {
        tokio::join!(
            receive_completed(provider.clone(), "req_first"),
            accept_chunked_response(&listener)
        )
    })
    .await
    .unwrap();
    (provider, listener, socket)
}

async fn assert_reused(provider: Arc<CodexProvider>, listener: TcpListener, mut socket: TcpStream) {
    let upstream = async {
        tokio::select! {
            () = write_chunked_completion(&mut socket) => {},
            _ = listener.accept() => panic!("second request opened a new connection"),
        }
        socket.write_all(b"0\r\n\r\n").await.unwrap();
    };
    timeout(Duration::from_secs(3), async {
        tokio::join!(receive_completed(provider, "req_second"), upstream);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn chunked_responses_reuse_http_connection_after_a_late_split_done() {
    let (provider, listener, mut socket) = completed_before_final_chunk().await;
    write_http_chunk(&mut socket, "data: [DO").await;
    write_http_chunk(&mut socket, "NE]\r\n\r\n").await;
    socket.write_all(b"0\r\n\r\n").await.unwrap();
    // 让 HTTP 驱动读到 EOF 并将连接放回空闲池
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_reused(provider, listener, socket).await;
}

#[tokio::test]
async fn compressed_sse_delivers_before_the_footer_and_reuses_the_connection() {
    for encoding in ["gzip", "zstd"] {
        let (provider, _, listener) = chunked_upstream().await;
        let upstream = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            socket.set_nodelay(true).unwrap();
            let body = start_chunked_completion(&mut socket, Some(encoding)).await;
            // 只送出 flush 的数据，等调用方收到终态后才发送压缩尾部和结束块
            let (bytes, split) = if encoding == "gzip" {
                let mut encoder = flate2::write::GzEncoder::new(Vec::new(), Default::default());
                encoder.write_all(body.as_bytes()).unwrap();
                encoder.flush().unwrap();
                let split = encoder.get_ref().len();
                (encoder.finish().unwrap(), split)
            } else {
                let mut encoder = zstd::stream::Encoder::new(Vec::new(), 1).unwrap();
                encoder.write_all(body.as_bytes()).unwrap();
                encoder.flush().unwrap();
                let split = encoder.get_ref().len();
                (encoder.finish().unwrap(), split)
            };
            write_http_chunk_bytes(&mut socket, &bytes[..split]).await;
            (socket, bytes, split)
        };
        let ((), (mut socket, bytes, split)) = timeout(Duration::from_secs(3), async {
            tokio::join!(
                receive_completed(provider.clone(), "req_compressed"),
                upstream
            )
        })
        .await
        .expect("SSE must not wait for the compression footer");
        assert!(bytes.len() > split);
        write_http_chunk_bytes(&mut socket, &bytes[split..]).await;
        socket.write_all(b"0\r\n\r\n").await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_reused(provider, listener, socket).await;
    }
}

#[tokio::test]
async fn generation_reuses_warmup_connection_after_a_late_final_chunk() {
    let (provider, quota, listener) = chunked_upstream().await;
    let upstream = async {
        let mut socket = accept_chunked_response(&listener).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        socket.write_all(b"0\r\n\r\n").await.unwrap();
        socket
    };
    let (summary, socket) = timeout(Duration::from_secs(5), async {
        tokio::join!(quota.execute_warmup("gpt-5.4"), upstream)
    })
    .await
    .unwrap();
    assert_eq!(summary.unwrap().warmed_up, 1);
    assert_reused(provider, listener, socket).await;
}

#[tokio::test]
async fn stalled_final_chunk_releases_the_http_connection() {
    let (_provider, _listener, mut socket) = completed_before_final_chunk().await;
    let mut byte = [0];
    let read = timeout(Duration::from_secs(1), socket.read(&mut byte))
        .await
        .expect("bounded wait for final chunk");
    assert_eq!(read.unwrap(), 0);
}

#[tokio::test]
async fn excess_tail_across_chunks_closes_before_the_final_chunk_timeout() {
    let (_provider, _listener, mut socket) = completed_before_final_chunk().await;
    socket
        .write_all(b"9\r\ndata: [DO\r\n8\r\nNE]\r\n\r\n!\r\n")
        .await
        .unwrap();
    let mut byte = [0];
    let read = timeout(Duration::from_millis(75), socket.read(&mut byte))
        .await
        .expect("oversized tail should stop reading immediately");
    // 超限后关闭时，若内核还有未读的分块边界，服务端会收到 RST
    match read {
        Ok(0) => {}
        Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
        other => panic!("expected a closed connection, got {other:?}"),
    }
}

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
