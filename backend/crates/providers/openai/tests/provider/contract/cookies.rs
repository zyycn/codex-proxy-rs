//! 验证真实响应头只写回一次，流内失败不重复处理 Cookie

use super::*;

pub(in crate::provider) fn cookie_provider(
    store: &Arc<MemoryAccountStore>,
    base_url: String,
) -> Arc<CodexProvider> {
    cookie_services(store, base_url).0
}

fn cookie_services(
    store: &Arc<MemoryAccountStore>,
    base_url: String,
) -> (
    Arc<CodexProvider>,
    Arc<CodexCredentialSelector>,
    Arc<CodexCredentialCatalogService>,
) {
    let profile = wire_profile();
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let leases = Arc::new(TestLeaseCoordinator::default());
    let cooldowns = Arc::new(MemoryCooldownPort::new());
    let catalog = Arc::new(CodexCredentialCatalogService::new(
        store.repository(),
        profile.clone(),
        http.clone(),
        base_url.clone(),
        catalog_cache(),
        crate::support::runtime_policy(),
    ));
    let quota = Arc::new(CodexCredentialQuotaService::new(
        store.repository(),
        profile.clone(),
        http.clone(),
        base_url.clone(),
        cooldowns.clone(),
        crate::support::runtime_policy(),
        Default::default(),
    ));
    let feedback = Arc::new(AccountFeedbackStats::default());
    let selector = Arc::new(CodexCredentialSelector::new(
        ProviderKind::new("openai").unwrap(),
        store.repository(),
        leases,
        Arc::new(MemorySessionAffinity::default()),
        Arc::new(MemorySessionExclusions::default()),
        Arc::clone(&quota),
        Arc::clone(&catalog),
        cooldowns,
        Arc::clone(&feedback),
        // 测试仅允许本机模拟上游，生产 Cookie 白名单不放宽
        CodexCookiePolicy::new(["cf_clearance", "oai-did"], ["127.0.0.1"]).unwrap(),
        store.clone(),
    ));
    let provider = Arc::new(
        CodexProvider::new(
            selector.clone(),
            catalog.clone(),
            quota,
            feedback,
            http,
            profile,
            base_url,
            Arc::new(CodexWebSocketPool::default()),
            0,
        )
        .unwrap(),
    );
    (provider, selector, catalog)
}

#[tokio::test]
async fn freeze_recovery_receives_upstream_outcome_without_rotating_response_cookies() {
    let completed_sse = format!(
        "event: response.created\ndata: {{\"type\":\"response.created\",\"response\":{{\"id\":\"resp_scope_capture\",\"model\":\"gpt-5.4\"}}}}\n\n{CAPTURE_COMPLETED_SSE}"
    );
    for (status, content_type, body) in [
        (
            400,
            "application/json",
            r#"{"error":{"message":"invalid model","type":"invalid_request_error"}}"#,
        ),
        (200, "text/event-stream", completed_sse.as_str()),
    ] {
        let store = Arc::new(MemoryAccountStore::default());
        let account_id = "acct_provider_contract";
        create_account(&store, account_id).await;
        let original = store.account(account_id).unwrap();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/codex/responses"))
            .respond_with(
                ResponseTemplate::new(status)
                    .insert_header("content-type", content_type)
                    .insert_header("set-cookie", "oai-did=changed; Path=/; Max-Age=3600")
                    .set_body_string(body),
            )
            .expect(1)
            .mount(&server)
            .await;
        let mut stream = cookie_provider(&store, server.uri())
            .execute(
                planned_request("openai", http_generate_operation()),
                probe_context(
                    "req_freeze_recovery",
                    AccountProbeTarget::FreezeRecovery(original.id().clone()),
                ),
            )
            .await
            .unwrap();
        let mut completed = false;
        let mut rejected = None;
        while let Some(event) = stream.next().await {
            match event {
                Ok(event) => {
                    completed |= event
                        .canonical_facts()
                        .iter()
                        .any(|fact| matches!(fact, GatewayEvent::Completed(_)))
                }
                Err(error) => {
                    assert_eq!(status, 400, "expected a completed probe: {error:?}");
                    rejected = error.upstream_status();
                    break;
                }
            }
        }
        assert_eq!(completed, status == 200);
        assert_eq!(rejected, (status == 400).then_some(400));
        assert_eq!(
            store.account(account_id).unwrap().revision(),
            original.revision()
        );
    }
}

#[tokio::test]
async fn outbound_redirected_response_cookies_keep_the_actual_origin_on_success_and_failure() {
    for status in [200, 400] {
        let store = Arc::new(MemoryAccountStore::default());
        create_account(&store, "acct_provider_contract").await;
        let original = store.account("acct_provider_contract").unwrap();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(status)
                    .insert_header("content-type", "text/event-stream")
                    .insert_header("set-cookie", "oai-did=foreign; Path=/; Max-Age=3600")
                    .set_body_string(if status == 200 {
                        CAPTURE_COMPLETED_SSE
                    } else {
                        r#"{"error":{"message":"invalid","type":"invalid_request_error"}}"#
                    }),
            )
            .expect(1)
            .mount(&server)
            .await;
        let target = format!(
            "{}/plugin-target",
            server.uri().replace("127.0.0.1", "localhost")
        );
        let mut stream = cookie_provider(&store, server.uri())
            .execute(
                planned_request("openai", http_generate_operation()),
                outbound_context("req_outbound_cookie_origin", move |request| {
                    let gateway_core::engine::middleware::outbound::Target::Http { uri, .. } =
                        &mut request.target
                    else {
                        panic!("HTTP target")
                    };
                    *uri = target.parse().unwrap();
                    Ok(())
                }),
            )
            .await
            .unwrap();
        let mut failed = false;
        while let Some(event) = stream.next().await {
            if event.is_err() {
                failed = true;
                break;
            }
        }
        assert_eq!(failed, status != 200);
        let current = store.account("acct_provider_contract").unwrap();
        assert_eq!(
            current.revision(),
            original.revision(),
            "localhost response must not be attributed to the allowed 127.0.0.1 origin"
        );
        assert!(
            store
                .repository()
                .load_complete_data(&current)
                .await
                .unwrap()
                .cookies()
                .is_empty()
        );
    }
}

#[tokio::test]
async fn outbound_websocket_cookies_keep_the_actual_opening_origin_on_success_and_failure() {
    for rejected in [false, true] {
        let store = Arc::new(MemoryAccountStore::default());
        create_account(&store, "acct_provider_contract").await;
        let original = store.account("acct_provider_contract").unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (release_server, finish) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            // 错误分支需要真实 HTTP 拒绝头；回调类型由 tungstenite 固定
            #[allow(clippy::result_large_err)]
            let result = tokio_tungstenite::accept_hdr_async_with_config(
                stream,
                |_request: &tungstenite::handshake::server::Request,
                 mut response: tungstenite::handshake::server::Response| {
                    if rejected {
                        return Err(tungstenite::http::Response::builder()
                            .status(400)
                            .header("set-cookie", "oai-did=foreign; Path=/; Max-Age=3600")
                            .body(Some(
                                r#"{"error":{"message":"invalid","type":"invalid_request_error"}}"#
                                    .to_owned(),
                            ))
                            .unwrap());
                    }
                    response.headers_mut().insert(
                        "set-cookie",
                        "oai-did=foreign; Path=/; Max-Age=3600".parse().unwrap(),
                    );
                    Ok(response)
                },
                Some(crate::transport::websocket_accept_config()),
            )
            .await;
            if rejected {
                assert!(result.is_err());
                return;
            }
            let mut socket = result.unwrap();
            assert!(matches!(
                socket.next().await.unwrap().unwrap(),
                Message::Text(_)
            ));
            socket.send(Message::Text(json!({"type":"response.completed", "response":{"id":"resp_foreign_origin","model":"gpt-5.4","status":"completed","output":[]}}).to_string().into())).await.unwrap();
            let _ = finish.await;
        });
        let target = format!("ws://localhost:{}/plugin-target", address.port());
        let operation = Operation::Generate(
            GenerateRequest::from_protocol_payload(
                ProtocolPayload::json_object(
                    "openai",
                    json!({"model":"gpt-5.4", "input":"hello"})
                        .as_object()
                        .unwrap()
                        .clone(),
                )
                .unwrap()
                .with_context(Map::from_iter([
                    ("use_websocket".into(), json!(true)),
                    (
                        "downstream_websocket_connection_id".into(),
                        json!("outbound-cookie-origin"),
                    ),
                ])),
            )
            .with_provider_session_state(
                ProviderSessionState::new(
                    "openai",
                    json!({
                        "account_id":"acct_provider_contract",
                        "conversation_id":"outbound-cookie-origin",
                        "continuation_scope":"connection_local"
                    })
                    .as_object()
                    .unwrap()
                    .clone(),
                )
                .unwrap(),
            ),
        );
        let mut stream = cookie_provider(&store, format!("http://{address}"))
            .execute(
                planned_request("openai", operation),
                outbound_context("req_outbound_ws_cookie_origin", move |request| {
                    let gateway_core::engine::middleware::outbound::Target::WebSocket { uri } =
                        &mut request.target
                    else {
                        panic!("WebSocket target")
                    };
                    *uri = target.parse().unwrap();
                    Ok(())
                }),
            )
            .await
            .unwrap();
        let mut failure = None;
        timeout(Duration::from_secs(5), async {
            while let Some(event) = stream.next().await {
                if let Err(error) = event {
                    failure = Some(error);
                    break;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(failure.is_some(), rejected, "{failure:?}");
        let current = store.account("acct_provider_contract").unwrap();
        assert_eq!(current.revision(), original.revision());
        assert!(
            store
                .repository()
                .load_complete_data(&current)
                .await
                .unwrap()
                .cookies()
                .is_empty()
        );
        let _ = release_server.send(());
        server.await.unwrap();
    }
}

#[tokio::test]
async fn response_cookies_are_saved_once_for_stream_and_opening_failures() {
    for streaming in [true, false] {
        let store = Arc::new(MemoryAccountStore::default());
        create_account(&store, "acct_provider_contract").await;
        let original = store.account("acct_provider_contract").unwrap();
        let server = MockServer::start().await;
        let failure = json!({"type":"error", "error":{"type":"server_error", "code":"server_error", "message":"backend unavailable"}});
        let response = if streaming {
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(format!("event: error\ndata: {failure}\n\n"))
        } else {
            ResponseTemplate::new(503).set_body_json(&failure)
        }
        .insert_header("set-cookie", "oai-did=current; Path=/; Max-Age=3600");
        Mock::given(method("POST"))
            .and(path("/codex/responses"))
            .respond_with(response)
            .expect(1)
            .mount(&server)
            .await;
        let mut stream = cookie_provider(&store, server.uri())
            .execute(
                planned_request("openai", http_generate_operation()),
                context("req_cookie_failure", CancellationToken::new()),
            )
            .await
            .unwrap();
        let mut failure = None;
        while let Some(event) = stream.next().await {
            if let Err(error) = event {
                failure = Some(error);
                break;
            }
        }
        assert!(failure.is_some(), "simulated upstream must fail");
        let current = store.account("acct_provider_contract").unwrap();
        assert_eq!(
            current.revision().get(),
            original.revision().get() + 1,
            "streaming={streaming}"
        );
        let data = store
            .repository()
            .load_complete_data(&current)
            .await
            .unwrap();
        assert_eq!(data.cookies()[0].value, "current");
        server.verify().await;
    }
}

async fn send_fast(provider: &Arc<CodexProvider>, request: &str) {
    let mut stream = Arc::clone(provider)
        .execute(
            planned_request("openai", http_generate_operation()),
            context_with_fast_policy(request, CancellationToken::new(), FastMode::Enabled),
        )
        .await
        .unwrap();
    while let Some(event) = stream.next().await {
        event.unwrap();
    }
}

#[tokio::test]
async fn credential_cookie_capture_and_deletion_keep_confirmed_fast_without_refetching() {
    let store = Arc::new(MemoryAccountStore::default());
    let id = "acct_provider_contract";
    create_account(&store, id).await;
    let server = MockServer::start().await;
    Mock::given(method("GET")).and(path("/codex/models")).respond_with(ResponseTemplate::new(200)
        .set_body_json(json!({"models":[{"slug":"gpt-5.4","display_name":"Test","service_tiers":[{"id":"priority","name":"Fast","description":"Fast"}]}]}))).expect(1).mount(&server).await;
    let (provider, selector, catalog) = cookie_services(&store, server.uri());
    let scope = contract_account_scope();
    catalog.refresh_catalogs().await.unwrap();
    let before = catalog
        .client_model_catalog(&scope, "openai", false)
        .await
        .unwrap();
    let original = store.account(id).unwrap();
    let completed = json!({"type":"response.completed","response":{
        "id":"resp_cookie_catalog","model":"gpt-5.4","status":"completed","output":[]}});
    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(format!("event: response.completed\ndata: {completed}\n\n")),
        )
        .expect(3)
        .mount(&server)
        .await;

    let origin = url::Url::parse(&server.uri()).unwrap();
    // 让下一条请求在数据库已提交、内存尚未发布的窗口入场，不靠 sleep 命中竞态
    let (committed, resume) = store.after_cookie_commit.hold();
    let cookie = ["oai-did=fixture; Path=/; Max-Age=3600".to_owned()];
    let writer = selector.capture_response_cookies(&original, None, &origin, &cookie);
    let reader = async {
        committed.await.unwrap();
        let invalidate = catalog.invalidate_accounts(std::slice::from_ref(original.id()));
        tokio::pin!(invalidate);
        assert!(futures::poll!(&mut invalidate).is_pending());
        let read = catalog.client_model_catalog(&scope, "openai", false);
        tokio::pin!(read);
        assert!(futures::poll!(&mut read).is_pending());
        let next_request = send_fast(&provider, "req_racing_cookie");
        tokio::pin!(next_request);
        assert!(futures::poll!(&mut next_request).is_pending());
        resume.send(()).unwrap();
        invalidate.await.unwrap();
        assert_eq!(read.await.unwrap(), before);
        next_request.await;
    };
    let (captured, ()) = tokio::join!(writer, reader);
    assert!(captured.unwrap().credential_revision.is_some());
    for (i, request) in ["req_after_capture", "req_after_clear"]
        .into_iter()
        .enumerate()
    {
        let account = store.account(id).unwrap();
        assert_eq!(
            account.revision().get(),
            original.revision().get() + 1 + i as u64
        );
        assert_eq!(
            catalog
                .client_model_catalog(&scope, "openai", false)
                .await
                .unwrap(),
            before
        );
        send_fast(&provider, request).await;
        if i == 0 {
            selector
                .capture_response_cookies(
                    &account,
                    None,
                    &origin,
                    &["oai-did=; Max-Age=0; Path=/".to_owned()],
                )
                .await
                .unwrap();
        }
    }
    catalog.refresh_catalogs().await.unwrap();
    let (_, _, restarted) = cookie_services(&store, server.uri());
    restarted.restore().await.unwrap();
    assert_eq!(
        restarted
            .client_model_catalog(&scope, "openai", false)
            .await
            .unwrap(),
        before
    );
    let sent = server.received_requests().await.unwrap();
    assert_eq!(
        sent.iter().filter(|r| r.method.as_str() == "GET").count(),
        1
    );
    let tiers: Vec<_> = sent
        .iter()
        .filter(|r| r.method.as_str() == "POST")
        .map(|r| captured_request_body(r)["service_tier"].clone())
        .collect();
    assert_eq!(
        tiers,
        [json!("priority"), json!("priority"), json!("priority")]
    );
    server.verify().await;
}

#[tokio::test]
async fn cookie_update_fences_a_late_catalog_write_without_losing_confirmed_models() {
    use provider_openai::credential::CodexCredentialCatalogError;
    let store = Arc::new(MemoryAccountStore::default());
    let id = "acct_provider_contract";
    create_account(&store, id).await;
    let server = MockServer::start().await;
    let (_, selector, catalog) = cookie_services(&store, server.uri());
    let captured: std::sync::atomic::AtomicUsize = Default::default();
    Mock::given(method("GET"))
        .and(path("/codex/models"))
        .respond_with(move |_: &wiremock::Request| {
            let slug = match captured.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                0 => "confirmed",
                1 => "stale",
                _ => "retried",
            };
            ResponseTemplate::new(200)
                .set_body_json(json!({"models":[{"slug":slug,"display_name":slug}]}))
        })
        .expect(3)
        .mount(&server)
        .await;
    catalog.refresh_catalogs().await.unwrap();
    let original = store.account(id).unwrap();
    let (held, release) = store.before_catalog_write.hold();
    let racing = catalog.refresh_account_catalog(original.id());
    let rotate = async {
        held.await.unwrap();
        selector
            .capture_response_cookies(
                &original,
                None,
                &url::Url::parse(&server.uri()).unwrap(),
                &["oai-did=synthetic; Path=/; Max-Age=3600".to_owned()],
            )
            .await
            .unwrap();
        release.send(()).unwrap();
    };
    let (result, ()) = tokio::join!(racing, rotate);
    assert!(matches!(
        result,
        Err(CodexCredentialCatalogError::ConcurrentUpdate)
    ));
    let current = store.account(id).unwrap();
    assert_eq!(
        catalog.cached_account_models(&current).unwrap().unwrap(),
        ["confirmed"]
    );
    assert_eq!(
        catalog
            .refresh_account_catalog(current.id())
            .await
            .unwrap()
            .models(),
        ["retried"]
    );
    server.verify().await;
}

#[tokio::test]
async fn cookie_capture_does_not_discard_another_accounts_concurrent_catalog() {
    let store = Arc::new(MemoryAccountStore::default());
    let id = "acct_cookie_primary";
    let peer_id = "acct_cookie_peer";
    create_account(&store, id).await;
    create_account(&store, peer_id).await;
    let server = MockServer::start().await;
    let (_, selector, catalog) = cookie_services(&store, server.uri());
    let calls = std::sync::atomic::AtomicUsize::new(0);
    Mock::given(method("GET"))
        .and(path("/codex/models"))
        .respond_with(move |_: &wiremock::Request| {
            let slug = if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 2 {
                "first"
            } else {
                "updated"
            };
            ResponseTemplate::new(200)
                .set_body_json(json!({"models":[{"slug":slug,"display_name":slug}]}))
        })
        .expect(3)
        .mount(&server)
        .await;
    catalog.refresh_catalogs().await.unwrap();
    let old = store.account(id).unwrap();
    let peer = store.account(peer_id).unwrap();
    let (held, resume) = store.before_catalog_write.hold();
    let refresh = catalog.refresh_account_catalog(peer.id());
    let capture = async {
        held.await.unwrap();
        selector
            .capture_response_cookies(
                &old,
                None,
                &url::Url::parse(&server.uri()).unwrap(),
                &["oai-did=synthetic; Path=/".into()],
            )
            .await
            .unwrap();
        resume.send(()).unwrap();
    };
    let (refreshed, ()) = tokio::join!(refresh, capture);
    assert_eq!(refreshed.unwrap().models(), ["updated"]);
    assert_eq!(
        catalog.cached_account_models(&peer).unwrap().unwrap(),
        ["updated"]
    );
    server.verify().await;
}

#[tokio::test]
async fn persisted_catalog_refresh_survives_cookie_updates_before_publication() {
    let store = Arc::new(MemoryAccountStore::default());
    let id = "acct_provider_contract";
    create_account(&store, id).await;
    let server = MockServer::start().await;
    let requests = std::sync::atomic::AtomicUsize::new(0);
    Mock::given(method("GET"))
        .and(path("/codex/models"))
        .respond_with(move |_: &wiremock::Request| {
            let slug = match requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                0 => "initial",
                _ => "updated",
            };
            ResponseTemplate::new(200)
                .set_body_json(json!({"models":[{"slug":slug,"display_name":slug}]}))
        })
        .expect(2)
        .mount(&server)
        .await;
    let (_, selector, catalog) = cookie_services(&store, server.uri());
    catalog.refresh_catalogs().await.unwrap();
    let original = store.account(id).unwrap();
    let (persisted, release) = store.after_catalog_write.hold();
    let refresh = catalog.refresh_account_catalog(original.id());
    let rotate = async {
        persisted.await.unwrap();
        let origin = url::Url::parse(&server.uri()).unwrap();
        for value in ["first", "second"] {
            selector
                .capture_response_cookies(
                    &store.account(id).unwrap(),
                    None,
                    &origin,
                    &[format!("oai-did={value}; Path=/")],
                )
                .await
                .unwrap();
        }
        release.send(()).unwrap();
    };
    let (result, ()) = tokio::join!(refresh, rotate);
    assert_eq!(result.unwrap().models(), ["updated"]);
    let current = store.account(id).unwrap();
    assert_eq!(current.revision().get(), original.revision().get() + 2);
    let (_, _, restored) = cookie_services(&store, server.uri());
    restored.restore().await.unwrap();
    for service in [&catalog, &restored] {
        assert_eq!(
            service.cached_account_models(&current).unwrap().unwrap(),
            ["updated"]
        );
        assert!(service.cached_account_models(&original).unwrap().is_none());
    }
    server.verify().await;
}

#[tokio::test]
async fn standalone_search_replays_cloudflare_cookies_without_rotating_the_credential() {
    let store = Arc::new(MemoryAccountStore::default());
    let id = "acct_provider_contract";
    create_account(&store, id).await;
    let original = store.account(id).unwrap();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/codex/alpha/search"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header(
                    "set-cookie",
                    "cf_clearance=fixture; Path=/codex; Max-Age=3600",
                )
                .set_body_json(json!({"output":"result"})),
        )
        .expect(2)
        .mount(&server)
        .await;
    let provider = cookie_provider(&store, server.uri());
    for request_id in ["req_search_first", "req_search_next"] {
        let payload = RawJsonPayload::new(
            "openai",
            Bytes::from_static(br#"{"commands":{"search_query":[{"q":"test"}]}}"#),
        )
        .unwrap();
        let operation = Operation::Search(StandaloneSearchRequest::from_raw_json(payload));
        let mut stream = provider
            .clone()
            .execute(
                planned_provider_endpoint_request("openai", operation),
                context(request_id, CancellationToken::new()),
            )
            .await
            .unwrap();
        while let Some(event) = stream.next().await {
            event.expect("search event");
        }
    }
    let sent = server.received_requests().await.unwrap();
    assert!(!sent[0].headers.contains_key("cookie"));
    assert_eq!(sent[1].headers["cookie"], "cf_clearance=fixture");
    let current = store.account(id).unwrap();
    assert_eq!(current.revision(), original.revision());
    assert!(
        store
            .repository()
            .load_complete_data(&current)
            .await
            .unwrap()
            .cookies()
            .is_empty()
    );
}
