//! 验证推理失败与真实使用在额度恢复和预热中的不同作用

use super::*;
use gateway_core::engine::provider::ProviderStream;

// 消费首个业务事件，确保额度头或事件已被采集，流仍未结束
async fn wait_for_quota_observation(stream: &mut ProviderStream) {
    timeout(Duration::from_secs(5), async {
        while let Some(event) = stream.next().await {
            if event
                .unwrap()
                .wire_event()
                .is_some_and(|wire| wire.event_type() == Some("response.created"))
            {
                return;
            }
        }
        panic!("stream ended before quota update");
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn weekly_limit_blocks_the_next_request_after_an_inflight_update() {
    for change_settings in [false, true] {
        let store = Arc::new(MemoryAccountStore::default());
        let id = "acct_provider_contract";
        create_account(&store, id).await;
        let configure = || {
            store.set_quota_settings(
                id,
                serde_json::from_value(json!({
                    "codex:18000s":{"limitPercent":95},
                    "codex:604800s":{"limitPercent":98}
                }))
                .unwrap(),
            );
        };
        let (base_url, release, server) =
            paused_quota_stream(false, true, "completed", Utc::now().timestamp() + 604800).await;
        let leases = Arc::new(TestLeaseCoordinator::default());
        let (provider, quota) = provider_and_quota_with_affinity_and_base_url_and_leases(
            &store,
            Arc::new(MemorySessionAffinity::default()),
            base_url,
            leases.clone(),
            0,
        );
        let initial = crate::support::quota_header_observations(
            &[
                ("x-codex-primary-used-percent".into(), "94".into()),
                ("x-codex-primary-window-minutes".into(), "300".into()),
                ("x-codex-secondary-used-percent".into(), "97".into()),
                ("x-codex-secondary-window-minutes".into(), "10080".into()),
            ],
            SystemTime::now(),
        );
        assert!(
            quota
                .synchronize_passive_rate_limits(&store.account(id).unwrap(), &initial)
                .await
                .unwrap()
        );
        if !change_settings {
            configure();
        }
        let execute = |request_id| {
            provider.clone().execute(
                planned_request("openai", http_generate_operation()),
                context(request_id, CancellationToken::new()),
            )
        };
        let mut stream = execute("req_weekly_limit").await.unwrap();
        wait_for_quota_observation(&mut stream).await;
        if change_settings {
            configure();
        } else {
            let named = crate::support::quota_header_observations(
                &[
                    ("x-codex-bengalfox-primary-used-percent".into(), "13".into()),
                    (
                        "x-codex-bengalfox-primary-window-minutes".into(),
                        "300".into(),
                    ),
                ],
                SystemTime::now(),
            );
            assert!(
                quota
                    .synchronize_passive_rate_limits(&store.account(id).unwrap(), &named)
                    .await
                    .unwrap()
            );
        }
        release.send(()).unwrap();
        while let Some(event) = stream.next().await {
            event.unwrap();
        }
        server.await.unwrap();
        drop(stream);
        assert!(
            store.account(id).unwrap().quota_paused(),
            "change_settings={change_settings}"
        );
        let Err(error) = execute("req_after_weekly_limit").await else {
            panic!("paused account admitted a new request")
        };
        assert_eq!(error.kind(), ProviderErrorKind::NoEligibleAccount);
        assert_eq!(error.send_state(), UpstreamSendState::NotSent);
        assert_eq!(leases.requests.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn inflight_quota_observations_preserve_a_newer_refresh() {
    for websocket in [false, true] {
        for headers in [false, true] {
            for ending in ["completed", "failed", "disconnect"] {
                let store = Arc::new(MemoryAccountStore::default());
                let id = "acct_provider_contract";
                create_account(&store, id).await;
                let reset_at = Utc::now().timestamp() + 604800;
                let (base_url, release, server) =
                    paused_quota_stream(websocket, headers, ending, reset_at - 3600).await;
                let provider = provider_with_base_url(&store, base_url);
                let operation = Operation::Generate(GenerateRequest::from_protocol_payload(
                    ProtocolPayload::json_object(
                        "openai",
                        json!({"model": "gpt-5.4", "input": "hello"})
                            .as_object()
                            .unwrap()
                            .clone(),
                    )
                    .unwrap()
                    .with_context(Map::from_iter([(
                        "use_websocket".to_owned(),
                        json!(websocket),
                    )])),
                ));
                let mut stream = provider
                    .execute(
                        planned_request("openai", operation),
                        context("req_quota_order", CancellationToken::new()),
                    )
                    .await
                    .unwrap();
                wait_for_quota_observation(&mut stream).await;

                let usage_server = MockServer::start().await;
                Mock::given(method("GET"))
                    .and(path("/api/codex/usage"))
                    .respond_with(ResponseTemplate::new(200).set_body_json(json!({"rate_limit": {
                        "allowed": true, "primary_window": {
                            "used_percent": 0, "limit_window_seconds": 604800, "reset_at": reset_at
                        }
                    }})))
                    .expect(1).mount(&usage_server).await;
                let (_, quota) = provider_and_quota_with_affinity_and_base_url_and_leases(
                    &store,
                    Arc::new(MemorySessionAffinity::default()),
                    usage_server.uri(),
                    Arc::new(TestLeaseCoordinator::default()),
                    0,
                );
                let account_id = ProviderAccountId::new(id).unwrap();
                quota.refresh_account(&account_id).await.unwrap();
                let refreshed = store.quota_json(id).unwrap();
                let refreshed_at = quota
                    .read_account(&account_id)
                    .await
                    .unwrap()
                    .unwrap()
                    .observed_at();
                release.send(()).unwrap();
                let mut failed = false;
                timeout(Duration::from_secs(5), async {
                    while let Some(event) = stream.next().await {
                        failed |= event.is_err();
                    }
                })
                .await
                .unwrap();
                server.await.unwrap();
                assert_eq!(
                    failed,
                    ending != "completed",
                    "{websocket}/{headers}/{ending}"
                );
                assert_eq!(
                    store.quota_json(id).unwrap(),
                    refreshed,
                    "{websocket}/{headers}/{ending}"
                );
                assert_eq!(
                    quota
                        .read_account(&account_id)
                        .await
                        .unwrap()
                        .unwrap()
                        .observed_at(),
                    refreshed_at
                );
            }
        }
    }
}

async fn paused_quota_stream(
    websocket: bool,
    headers: bool,
    ending: &'static str,
    reset_at: i64,
) -> (String, oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let (release, released) = oneshot::channel();
    let task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let quota_headers = [
            ("x-codex-primary-used-percent", "98".to_owned()),
            ("x-codex-primary-window-minutes", "10080".to_owned()),
            ("x-codex-primary-reset-at", reset_at.to_string()),
        ];
        let mut initial = Vec::new();
        if !headers {
            initial.push(json!({"type": "codex.rate_limits", "rate_limits": {
                "primary": {"used_percent": 98, "window_minutes": 10080, "reset_at": reset_at}
            }}));
        }
        initial.push(json!({"type": "response.created", "response": {"id": "resp_quota_usage", "model": "gpt-5.4"}}));
        let terminal = if ending == "completed" {
            json!({"type": "response.completed", "response": {"id": "resp_quota_usage", "model": "gpt-5.4", "status": "completed", "output": [], "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}}})
        } else {
            json!({"type": "response.failed", "response": {"error": {"code": "server_error", "message": "failed"}}})
        };
        if websocket {
            let mut socket =
                crate::transport::accept_codex_test_websocket_with(socket, |_, response| {
                    if headers {
                        for (name, value) in &quota_headers {
                            response.headers_mut().insert(*name, value.parse().unwrap());
                        }
                    }
                })
                .await;
            socket.next().await.unwrap().unwrap();
            for event in initial {
                socket
                    .send(Message::Text(event.to_string().into()))
                    .await
                    .unwrap();
            }
            released.await.unwrap();
            if ending != "disconnect" {
                socket
                    .send(Message::Text(terminal.to_string().into()))
                    .await
                    .unwrap();
            }
        } else {
            read_http_request(&mut socket).await;
            let mut response = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n".to_owned();
            if headers {
                for (name, value) in &quota_headers {
                    response.push_str(&format!("{name}: {value}\r\n"));
                }
            }
            response.push_str("\r\n");
            socket.write_all(response.as_bytes()).await.unwrap();
            for event in initial {
                write_http_chunk(&mut socket, &sse_event(event)).await;
            }
            released.await.unwrap();
            if ending != "disconnect" {
                write_http_chunk(&mut socket, &sse_event(terminal)).await;
                socket.write_all(b"0\r\n\r\n").await.unwrap();
            }
        }
    });
    (base_url, release, task)
}

#[tokio::test]
async fn stream_quota_facts_skip_warmup_only_after_usage() {
    for ending in ["failed", "error", "eof", "malformed", "completed"] {
        for output_seen in [false, true] {
            let store = Arc::new(MemoryAccountStore::default());
            let account_id = "acct_provider_contract";
            create_account(&store, account_id).await;
            store.set_quota_settings(
                account_id,
                serde_json::from_value(json!({
                    "codex:18000s": {"warmup": {"model": "gpt-5.4"}}
                }))
                .unwrap(),
            );
            let now = Utc::now();
            let reset = now.timestamp() - 600;
            let observed_at = SystemTime::from(now - chrono::Duration::seconds(660));
            let account = store.account(account_id).unwrap();
            let usage = |reset| {
                json!({"rate_limit": {"allowed": true, "primary_window": {
                    "used_percent": 0, "limit_window_seconds": 18000, "reset_at": reset
                }}})
            };
            store
                .compare_and_swap_quota(QuotaObservation {
                    account_id: account.id().clone(),
                    expected_revision: account.revision(),
                    quota: OpaqueProviderData::new(usage(reset).as_object().unwrap().clone()),
                    observed_at,
                    state: QuotaState::allowed(observed_at),
                    merge_base: None,
                    quota_pause: None,
                    expected_connection: None,
                    plan_type: None,
                })
                .await
                .unwrap();
            let server = MockServer::start().await;
            let (provider, quota) = provider_and_quota_with_affinity_and_base_url_and_leases(
                &store,
                Arc::new(MemorySessionAffinity::default()),
                server.uri(),
                Arc::new(TestLeaseCoordinator::default()),
                0,
            );
            quota
                .execute_bucket_warmup_at(now - chrono::Duration::seconds(601))
                .await
                .unwrap();
            let rate_limit = json!({"type": "codex.rate_limits", "rate_limits": {
                "allowed": true, "primary": {"used_percent": 0, "window_minutes": 300,
                "reset_at": reset + 18000}
            }});
            let mut body = sse_event(json!({"type": "response.created", "response": {
                "id": "resp_quota_usage", "model": "gpt-5.4"
            }}));
            body.push_str(&sse_event(rate_limit));
            if output_seen {
                body.push_str(&sse_event(json!({"type": "response.output_text.delta",
                    "item_id": "msg_1", "output_index": 0, "content_index": 0, "delta": "hello"
                })));
            }
            body.push_str(&match ending {
                "failed" => sse_event(json!({"type": "response.failed", "status_code": 400,
                    "response": {"id": "resp_quota_usage", "status": "failed", "error": {
                        "code": "invalid_request_error", "message": "fixture rejection"
                    }}
                })),
                "error" => sse_event(json!({"type": "error", "status": 400, "error": {
                    "type": "invalid_request_error", "code": "invalid_request_error",
                    "message": "fixture rejection"
                }})),
                "malformed" => "event: response.completed\ndata: {invalid json}\n\n".to_owned(),
                "completed" => completed_response(),
                _ => String::new(),
            });
            Mock::given(method("POST"))
                .and(path("/codex/responses"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .insert_header("content-type", "text/event-stream")
                        .insert_header("x-codex-primary-used-percent", "0")
                        .insert_header("x-codex-primary-window-minutes", "300")
                        .insert_header("x-codex-primary-reset-at", (reset + 18000).to_string())
                        .set_body_string(body),
                )
                .up_to_n_times(1)
                .with_priority(1)
                .expect(1)
                .mount(&server)
                .await;
            let mut stream = provider
                .execute(
                    planned_request("openai", http_generate_operation()),
                    context("req_quota_usage", CancellationToken::new()),
                )
                .await
                .unwrap();
            while let Some(event) = stream.next().await {
                if let Err(error) = event {
                    assert_ne!(ending, "completed", "successful fixture failed: {error}");
                    break;
                }
            }
            drop(stream);
            let saved = store.quota_json(account_id).unwrap();
            assert_eq!(
                saved.pointer("/rate_limits_by_limit_id/codex/primary_window/used_percent"),
                Some(&json!(0.0))
            );
            let used_quota = output_seen || ending == "completed";
            assert_eq!(
                saved.pointer("/_cpr_bucket_last_used_at/codex").is_some(),
                used_quota,
                "{ending}"
            );

            let expected_warmups = u64::from(!used_quota);
            Mock::given(method("GET"))
                .and(path("/api/codex/usage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(usage(reset + 18000)))
                .expect(expected_warmups)
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/codex/responses"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .insert_header("content-type", "text/event-stream")
                        .set_body_string(completed_response()),
                )
                .expect(expected_warmups)
                .mount(&server)
                .await;
            assert_eq!(
                quota
                    .execute_bucket_warmup_at(Utc::now())
                    .await
                    .unwrap()
                    .warmed_up,
                expected_warmups,
                "{ending}, output={output_seen}"
            );
            server.verify().await;
        }
    }
}

fn sse_event(value: serde_json::Value) -> String {
    format!("data: {value}\n\n")
}

fn completed_response() -> String {
    sse_event(json!({"type": "response.completed", "response": {
        "id": "resp_quota_usage", "model": "gpt-5.4", "status": "completed", "output": [],
        "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}
    }}))
}

fn output_and_completion() -> String {
    sse_event(json!({"type":"response.output_text.delta",
        "item_id":"msg_1","output_index":0,"content_index":0,"delta":"hello"
    })) + &completed_response()
}

async fn exhausted_team(
    store: &Arc<MemoryAccountStore>,
    server: &MockServer,
    reset_at: i64,
) -> (Arc<CodexProvider>, Arc<CodexCredentialQuotaService>) {
    let id = "acct_provider_contract";
    create_account(store, id).await;
    store.enable_quota_credits(id);
    let (provider, quota) = provider_and_quota_with_affinity_and_base_url_and_leases(
        store,
        Arc::new(MemorySessionAffinity::default()),
        server.uri(),
        Arc::new(TestLeaseCoordinator::default()),
        0,
    );
    let window = json!({"used_percent": 100, "limit_window_seconds": 18000, "reset_at": reset_at});
    Mock::given(method("GET"))
        .and(path("/api/codex/usage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "plan_type":"team", "rate_limit":{"allowed":false, "limit_reached":true,
                "primary_window": window}, "credits": {"balance":"500"}
        })))
        .mount(server)
        .await;
    quota
        .refresh_account(store.account(id).unwrap().id())
        .await
        .unwrap();
    (provider, quota)
}

fn credit_confirmation() -> ResponseTemplate {
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .insert_header("x-codex-credits-has-credits", "true")
        .set_body_string(output_and_completion())
}

#[tokio::test]
async fn legacy_subscription_denial_allows_one_probe_but_a_later_spend_denial_blocks_it() {
    for (refresh, spend_denied) in [(false, false), (true, false), (false, true), (true, true)] {
        let store = Arc::new(MemoryAccountStore::default());
        let server = MockServer::start().await;
        let (_, quota) = exhausted_team(&store, &server, Utc::now().timestamp() + 18000).await;
        let id = "acct_provider_contract";
        let account = store.account(id).unwrap();
        let state = account.quota();
        // 旧版 /usage 的 allowed=false 与窗口同一次落库，真实支出拒绝单独写入访问状态
        let denied = if spend_denied {
            QuotaState::exhausted(QuotaEvidence::ProviderDenied, SystemTime::now(), None)
        } else {
            QuotaState::exhausted(
                QuotaEvidence::ProviderDenied,
                state.observed_at().unwrap(),
                state.reset_at(),
            )
        };
        store
            .apply_quota_access(QuotaAccessChange {
                account_id: account.id().clone(),
                expected_revision: account.revision(),
                state: denied,
            })
            .await
            .unwrap();
        if refresh {
            quota.refresh_account(account.id()).await.unwrap();
            quota.refresh_account(account.id()).await.unwrap();
        }
        Mock::given(method("POST"))
            .and(path("/codex/responses"))
            .respond_with(credit_confirmation())
            .expect(u64::from(!spend_denied))
            .mount(&server)
            .await;
        let execute = || {
            provider_with_base_url(&store, server.uri()).execute(
                planned_request("openai", http_generate_operation()),
                context("req_legacy", CancellationToken::new()),
            )
        };
        if !spend_denied {
            let mut stream = execute().await.expect("legacy subscription exhaustion");
            while let Some(event) = stream.next().await {
                event.unwrap();
            }
            assert_eq!(
                store.account(id).unwrap().quota().evidence(),
                Some(QuotaEvidence::CreditsAvailable)
            );
        } else {
            let Err(error) = execute().await else {
                panic!("spend denial bypassed")
            };
            assert_eq!(error.kind(), ProviderErrorKind::AccountPoolQuotaExhausted);
            assert_eq!(error.send_state(), UpstreamSendState::NotSent);
        }
        server.verify().await;
    }
}

#[tokio::test]
async fn claimed_probe_accepts_credit_confirmation_after_reset_unless_a_new_denial_arrived() {
    for new_denial in [false, true] {
        let store = Arc::new(MemoryAccountStore::default());
        let server = MockServer::start().await;
        let reset = Utc::now().timestamp() + 3;
        let (provider, _) = exhausted_team(&store, &server, reset).await;
        Mock::given(method("POST"))
            .and(path("/codex/responses"))
            .respond_with(credit_confirmation())
            .expect(1)
            .mount(&server)
            .await;
        let mut stream = provider
            .execute(
                planned_request("openai", http_generate_operation()),
                context("req_probe_across_reset", CancellationToken::new()),
            )
            .await
            .unwrap();
        let id = "acct_provider_contract";
        let account = store.account(id).unwrap();
        if new_denial {
            store
                .apply_quota_access(QuotaAccessChange {
                    account_id: account.id().clone(),
                    expected_revision: account.revision(),
                    state: QuotaState::exhausted(
                        QuotaEvidence::UsageLimitReached,
                        SystemTime::now(),
                        None,
                    ),
                })
                .await
                .unwrap();
        } else {
            // 选号已领取探测，等原窗口到期后再消费当前请求的响应
            let reset_at = account.quota().reset_at().unwrap();
            while let Ok(remaining) = reset_at.duration_since(SystemTime::now()) {
                tokio::time::sleep(remaining).await;
            }
        }
        while let Some(event) = stream.next().await {
            event.unwrap();
        }
        let expected = if new_denial {
            QuotaEvidence::UsageLimitReached
        } else {
            QuotaEvidence::CreditsAvailable
        };
        assert_eq!(
            store.account(id).unwrap().quota().evidence(),
            Some(expected)
        );
        server.verify().await;
    }
}

#[tokio::test]
async fn exhausted_subscription_probes_credits_once_and_observes_the_real_response() {
    for confirm in [true, false] {
        let store = Arc::new(MemoryAccountStore::default());
        let id = "acct_provider_contract";
        let server = MockServer::start().await;
        let (provider, quota) =
            exhausted_team(&store, &server, Utc::now().timestamp() + 18000).await;
        let account = store.account(id).unwrap();
        let snapshot = quota.refresh_account(account.id()).await.unwrap();
        assert!(snapshot.quota().is_exhausted());
        let response = if confirm {
            credit_confirmation()
        } else {
            ResponseTemplate::new(429).set_body_json(json!({
                "error":{"type":"usage_limit_reached","message":"usage limit reached",
                    "resets_at":Utc::now().timestamp() + 18000}
            }))
        };
        Mock::given(method("POST"))
            .and(path("/codex/responses"))
            .respond_with(response)
            .expect(1)
            .mount(&server)
            .await;
        let other = provider_with_base_url(&store, server.uri());
        let execute = |provider: Arc<CodexProvider>, request_id| {
            provider.execute(
                planned_request("openai", http_generate_operation()),
                context(request_id, CancellationToken::new()),
            )
        };
        let (a, b) = tokio::join!(
            execute(provider.clone(), "req_probe_a"),
            execute(other, "req_probe_b")
        );
        let (mut stream, blocked) = match (a, b) {
            (Ok(stream), Err(error)) | (Err(error), Ok(stream)) => (stream, error),
            _ => panic!("only one concurrent probe may be admitted"),
        };
        assert_eq!(blocked.kind(), ProviderErrorKind::AccountPoolQuotaExhausted);
        assert_eq!(blocked.send_state(), UpstreamSendState::NotSent);
        let mut failure = None;
        while let Some(event) = stream.next().await {
            if let Err(error) = event {
                failure = Some(error.kind());
                break;
            }
        }
        let current = store.account(id).unwrap();
        if confirm {
            assert_eq!(failure, None);
            assert_eq!(
                current.quota().evidence(),
                Some(QuotaEvidence::CreditsAvailable)
            );
        } else {
            assert_eq!(failure, Some(ProviderErrorKind::QuotaExhausted));
            assert_eq!(
                current.quota().evidence(),
                Some(QuotaEvidence::UsageLimitReached)
            );
            quota.refresh_account(account.id()).await.unwrap();
            let Err(blocked) = execute(provider, "req_probe_after_denial").await else {
                panic!("a denied probe must not be repeated");
            };
            assert_eq!(blocked.kind(), ProviderErrorKind::AccountPoolQuotaExhausted);
        }
        server.verify().await;
    }
}

#[tokio::test]
async fn credit_probe_survives_round_robin_and_session_admission_conflicts() {
    use gateway_core::account::{AccountSelectionPolicy, RotationStrategy};
    use gateway_core::provider_ports::{ProviderAccountAdmission, ProviderSessionAffinityPort};

    for round_robin in [true, false] {
        let store = Arc::new(MemoryAccountStore::default());
        let server = MockServer::start().await;
        let id = "acct_provider_contract";
        let (_, quota) = exhausted_team(&store, &server, Utc::now().timestamp() + 18000).await;
        Mock::given(method("POST"))
            .and(path("/codex/responses"))
            .respond_with(credit_confirmation())
            .expect(1)
            .mount(&server)
            .await;
        let affinity = Arc::new(MemorySessionAffinity::default());
        let leases = Arc::new(TestLeaseCoordinator::default());
        let provider = provider_with_affinity_and_base_url_and_leases(
            &store,
            affinity.clone(),
            server.uri(),
            leases.clone(),
        );
        let kind = ProviderKind::new("openai").unwrap();
        let rotation = AccountSelectionPolicy::new(RotationStrategy::RoundRobin, NonZeroU32::MIN);
        let policy = if round_robin {
            rotation
        } else {
            account_policy()
        };
        let attempt = session_binding::context_with_affinity_policy(
            "req_probe",
            contract_account_scope(),
            policy,
        );
        let key = attempt.client_api_key_ref().clone();
        let (held, resume) = affinity.before_admission.hold();
        let select = provider.execute(
            planned_request("openai", http_generate_operation()),
            attempt,
        );
        let peer = provider_with_affinity_and_base_url(&store, affinity.clone(), server.uri());
        let race = async {
            timeout(Duration::from_secs(5), held)
                .await
                .unwrap()
                .unwrap();
            let session = affinity.lookup_keys()[0].clone();
            // 已有请求领取时，另一实例不能提前推进游标或写入会话绑定
            let other = session_binding::context_with_affinity_policy(
                "req_contender",
                contract_account_scope(),
                rotation,
            );
            let Err(error) = peer
                .clone()
                .execute(planned_request("openai", http_generate_operation()), other)
                .await
            else {
                panic!("duplicate credit probe")
            };
            assert_eq!(error.kind(), ProviderErrorKind::AccountPoolQuotaExhausted);
            assert_eq!(error.send_state(), UpstreamSendState::NotSent);
            assert_eq!(affinity.round_robin_cursor(&kind, &key).await.unwrap(), 0);
            assert_eq!(affinity.binding_count(), 0);
            if round_robin {
                let competing = ProviderAccountAdmission::RoundRobin {
                    client_key: &key,
                    cursor: 0,
                    session: None,
                };
                assert!(affinity.admit_account(&kind, competing).await.unwrap());
            } else {
                create_account(&store, "acct_affinity").await;
                affinity.seed_binding(
                    &kind,
                    &session,
                    ProviderAccountId::new("acct_affinity").unwrap(),
                );
                // 同一耗尽窗口的刷新改变快照版本，但不能让未发出的请求耗掉资格
                quota
                    .refresh_account(store.account(id).unwrap().id())
                    .await
                    .unwrap();
            }
            resume.send(()).unwrap();
        };
        let (selected, ()) = tokio::join!(select, race);
        let mut stream = selected.expect("retry admission after conflict");
        if !round_robin {
            // 原请求改走新绑定的账号，刚才竞争失败的实例仍能接手未使用的机会
            assert_eq!(
                stream.metadata().account_id().unwrap().as_str(),
                "acct_affinity"
            );
            drop(stream);
            let next = session_binding::affinity_attempt(
                "req_after_conflict",
                contract_account_scope(),
                account_policy(),
                Some(store.account(id).unwrap().id().clone()),
            );
            stream = peer
                .execute(planned_request("openai", http_generate_operation()), next)
                .await
                .expect("another instance can claim the unused attempt");
        }
        assert_eq!(stream.metadata().account_id().unwrap().as_str(), id);
        while let Some(event) = stream.next().await {
            event.unwrap();
        }
        assert_eq!(leases.requests.lock().unwrap().len(), 2);
        assert_eq!(
            affinity.round_robin_cursor(&kind, &key).await.unwrap(),
            if round_robin { 2 } else { 0 }
        );
        assert_eq!(
            store.account(id).unwrap().quota().evidence(),
            Some(QuotaEvidence::CreditsAvailable)
        );
        server.verify().await;
    }
}

#[tokio::test]
async fn credit_probe_waits_for_capacity_and_never_reuses_old_credits() {
    let store = Arc::new(MemoryAccountStore::default());
    let id = "acct_provider_contract";
    create_account(&store, id).await;
    store.enable_quota_credits(id);
    let server = MockServer::start().await;
    let leases = Arc::new(TestLeaseCoordinator::default());
    let (provider, quota) = provider_and_quota_with_affinity_and_base_url_and_leases(
        &store,
        Arc::new(MemorySessionAffinity::default()),
        server.uri(),
        leases.clone(),
        0,
    );
    for used in ["20", "100"] {
        let mut headers = vec![
            ("x-codex-primary-used-percent".into(), used.into()),
            ("x-codex-primary-window-minutes".into(), "300".into()),
        ];
        if used == "20" {
            headers.extend([
                ("x-codex-credits-has-credits".into(), "true".into()),
                ("x-codex-credits-unlimited".into(), "false".into()),
            ]);
        }
        let observations = crate::support::quota_header_observations(&headers, SystemTime::now());
        quota
            .synchronize_passive_rate_limits(&store.account(id).unwrap(), &observations)
            .await
            .unwrap();
    }
    assert!(store.account(id).unwrap().quota().is_exhausted());
    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .insert_header("x-codex-primary-used-percent", "100")
                .insert_header("x-codex-primary-window-minutes", "300")
                .set_body_string(output_and_completion()),
        )
        .expect(1)
        .mount(&server)
        .await;
    let execute = |provider: Arc<CodexProvider>, request_id, cancel| {
        provider.execute(
            planned_request("openai", http_generate_operation()),
            context(request_id, cancel),
        )
    };
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let Err(error) = execute(provider.clone(), "req_cancelled", cancelled).await else {
        panic!("cancelled request admitted");
    };
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
    *leases.busy.lock().unwrap() = true;
    let Err(error) = execute(provider.clone(), "req_busy", CancellationToken::new()).await else {
        panic!("busy account admitted");
    };
    assert_eq!(error.kind(), ProviderErrorKind::AccountCapacityUnavailable);
    *leases.busy.lock().unwrap() = false;
    let mut stream = execute(provider, "req_available", CancellationToken::new())
        .await
        .unwrap();
    while let Some(event) = stream.next().await {
        event.unwrap();
    }
    assert!(store.account(id).unwrap().quota().is_exhausted());
    let restarted = provider_with_base_url(&store, server.uri());
    let Err(error) = execute(restarted, "req_repeat", CancellationToken::new()).await else {
        panic!("success without credit evidence must not enable more requests");
    };
    assert_eq!(error.kind(), ProviderErrorKind::AccountPoolQuotaExhausted);
    server.verify().await;
}

#[tokio::test]
async fn credit_probe_respects_explicit_restrictions_and_account_settings() {
    use gateway_protocol::openai::events::parse_rate_limits_event;
    use provider_openai::transport::CodexRateLimitObservation;

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;
    for (enabled, paused, metadata) in [
        (false, false, json!({})),
        (true, true, json!({})),
        (
            true,
            false,
            json!({"credits":{"has_credits":false, "balance":"500"}}),
        ),
        (
            true,
            false,
            json!({"credits":{"overage_limit_reached":true}}),
        ),
        (true, false, json!({"spend_control":{"reached":true}})),
        (
            true,
            false,
            json!({"rate_limit_reached_type":{"type":"workspace_limit_reached"}}),
        ),
    ] {
        let store = Arc::new(MemoryAccountStore::default());
        let id = "acct_provider_contract";
        create_account(&store, id).await;
        if enabled {
            store.enable_quota_credits(id);
        }
        if paused {
            store.set_quota_settings(
                id,
                serde_json::from_value(json!({"codex:18000s":{"limitPercent":95}})).unwrap(),
            );
        }
        let (provider, quota) = provider_and_quota_with_affinity_and_base_url_and_leases(
            &store,
            Arc::new(MemorySessionAffinity::default()),
            server.uri(),
            Arc::new(TestLeaseCoordinator::default()),
            0,
        );
        let mut event = json!({"type":"codex.rate_limits", "rate_limits":{
            "primary":{"used_percent":100,"window_minutes":300}
        }});
        event
            .as_object_mut()
            .unwrap()
            .extend(metadata.as_object().unwrap().clone());
        let observation = CodexRateLimitObservation {
            rate_limits: parse_rate_limits_event(&event).unwrap(),
            observed_at: SystemTime::now(),
        };
        quota
            .synchronize_passive_rate_limits(&store.account(id).unwrap(), &[observation])
            .await
            .unwrap();
        let account = store.account(id).unwrap();
        assert!(account.quota().is_exhausted());
        assert_eq!(account.quota_paused(), paused);
        let Err(error) = provider
            .execute(
                planned_request("openai", http_generate_operation()),
                context("req_restricted", CancellationToken::new()),
            )
            .await
        else {
            panic!("unexpected credit probe for enabled={enabled} paused={paused} {metadata}");
        };
        assert_eq!(error.send_state(), UpstreamSendState::NotSent);
    }
    server.verify().await;
}

#[tokio::test]
async fn disconnected_stream_preserves_quota_facts_without_marking_usage() {
    let store = Arc::new(MemoryAccountStore::default());
    let account_id = "acct_provider_contract";
    create_account(&store, account_id).await;
    let body = sse_event(json!({"type": "codex.rate_limits", "rate_limits": {
        "primary": {"used_percent": 0, "window_minutes": 300,
            "reset_at": Utc::now().timestamp() + 18000}
    }})) + &sse_event(json!({"type": "response.created", "response": {
        "id": "resp_disconnect", "model": "gpt-5.4"
    }}));
    let (base_url, _release, _first_chunk_sent, server) =
        paused_chunked_sse_server(body, String::new()).await;
    let (provider, _) = provider_and_quota_with_affinity_and_base_url_and_leases(
        &store,
        Arc::new(MemorySessionAffinity::default()),
        base_url,
        Arc::new(TestLeaseCoordinator::default()),
        0,
    );
    let mut stream = provider
        .execute(
            planned_request("openai", http_generate_operation()),
            context("req_quota_disconnect", CancellationToken::new()),
        )
        .await
        .unwrap();
    stream.next().await.unwrap().unwrap();
    server.abort();
    let mut failed = false;
    while let Some(event) = stream.next().await {
        if event.is_err() {
            failed = true;
            break;
        }
    }
    assert!(failed, "the fixture must fail while reading the stream");
    let saved = store.quota_json(account_id).unwrap();
    assert_eq!(
        saved.pointer("/rate_limits_by_limit_id/codex/primary_window/used_percent"),
        Some(&json!(0.0))
    );
    assert!(saved.get("_cpr_bucket_last_used_at").is_none());
}

#[tokio::test]
async fn exhausted_pool_reports_the_earliest_complete_reset_in_scope() {
    let store = Arc::new(MemoryAccountStore::default());
    let server = MockServer::start().await;
    let (provider, quota) = provider_and_quota_with_affinity_and_base_url_and_leases(
        &store,
        Arc::new(MemorySessionAffinity::default()),
        server.uri(),
        Arc::new(TestLeaseCoordinator::default()),
        0,
    );
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let at = |seconds: u64| SystemTime::UNIX_EPOCH + Duration::from_secs(now + seconds);
    for (id, short, short_used, weekly_used, weekly_reset) in [
        ("acct_provider_contract", 60, 100, 100, Some(now + 7200)),
        ("acct_scope_new", 3600, 100, 40, Some(now + 7200)),
        ("acct_outside_scope", 30, 100, 40, Some(now + 7200)),
        // 达到本地上限且上游整号拒绝，两个窗口均未用完
        ("acct_scope_old", 120, 95, 40, Some(now + 7200)),
        // 两个窗口均已耗尽，其中一个缺少重置时间
        ("acct_scope_same", 180, 100, 100, None),
    ] {
        create_account(&store, id).await;
        store.set_quota_settings(
            id,
            serde_json::from_value(json!({"codex:18000s": {"limitPercent": 95}})).unwrap(),
        );
        let account = store.account(id).unwrap();
        let mut weekly = json!({"used_percent": weekly_used, "limit_window_seconds": 604800});
        if let Some(reset) = weekly_reset {
            weekly["reset_at"] = reset.into();
        }
        let _usage = Mock::given(method("GET"))
            .and(path("/api/codex/usage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "rate_limit": {
                    "allowed": false,
                    "primary_window": {"used_percent": short_used, "limit_window_seconds": 18000, "reset_at": now + short},
                    "secondary_window": weekly
                }
            })))
            .expect(1)
            .mount_as_scoped(&server)
            .await;
        quota.refresh_account(account.id()).await.unwrap();
        let refreshed = store.account(id).unwrap();
        assert!(refreshed.quota_paused());
        assert!(refreshed.quota().is_exhausted());
        // 复查照常从第一个到期窗口开始，不跟随客户端的重试建议
        assert_eq!(refreshed.quota().reset_at(), Some(at(short)));
    }
    // 同时验证热缓存和重新从持久化额度恢复的投影
    for provider in [provider, provider_with_base_url(&store, server.uri())] {
        for operation in [http_generate_operation(), generate_operation()] {
            let Err(error) = Arc::clone(&provider)
                .execute(
                    planned_request("openai", operation),
                    context("req_exhausted_pool_reset", CancellationToken::new()),
                )
                .await
            else {
                panic!("exhausted pool must fail before opening an upstream stream");
            };
            assert_eq!(error.kind(), ProviderErrorKind::AccountPoolQuotaExhausted);
            assert_eq!(error.send_state(), UpstreamSendState::NotSent);
            assert!(error.retry_after().is_some());
            let gateway = gateway_core::error::GatewayError::from_provider(&error);
            assert_eq!(gateway.quota_reset_at(), Some(at(3600)));
        }
    }
}

#[tokio::test]
async fn duration_only_usage_limit_tracks_the_window_named_by_the_denial() {
    for (minutes, other_minutes, other_used, active_limit, recovers) in [
        (300, 10080, 45, "codex", true),
        (10080, 300, 45, "", true),
        (43200, 10080, 45, "", true),
        (10080, 300, 100, "", false),
        (10080, 10080, 45, "", false),
        (10080, 300, 45, "spark", false),
    ] {
        let store = Arc::new(MemoryAccountStore::default());
        let id = "acct_provider_contract";
        create_account(&store, id).await;
        let account = store.account(id).unwrap();
        let now = Utc::now().timestamp();
        let usage = |used, reset| {
            json!({"rate_limit": {
                "allowed": true,
                "primary_window": {"used_percent": other_used, "limit_window_seconds": i64::from(other_minutes) * 60, "reset_at": now + 7200},
                "secondary_window": {"used_percent": used, "limit_window_seconds": i64::from(minutes) * 60, "reset_at": reset}
            }})
        };
        let observed_at = SystemTime::now() - Duration::from_secs(120);
        store
            .compare_and_swap_quota(QuotaObservation {
                account_id: account.id().clone(),
                expected_revision: account.revision(),
                quota: OpaqueProviderData::new(usage(99, now - 60).as_object().unwrap().clone()),
                observed_at,
                state: QuotaState::allowed(observed_at),
                merge_base: None,
                quota_pause: None,
                expected_connection: None,
                plan_type: None,
            })
            .await
            .unwrap();

        let server = MockServer::start().await;
        let (provider, quota) = provider_and_quota_with_affinity_and_base_url_and_leases(
            &store,
            Arc::new(MemorySessionAffinity::default()),
            server.uri(),
            Arc::new(TestLeaseCoordinator::default()),
            0,
        );
        let error = json!({"type": "usage_limit_reached", "code": "usage_limit_reached",
            "limit_window_minutes": minutes});
        let mut refusal = if minutes == 43200 {
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse_event(json!({"type": "response.failed",
                    "response": {"id": "resp_limit", "status": "failed", "error": error}})))
        } else {
            ResponseTemplate::new(429).set_body_json(json!({"error": error}))
        };
        if !active_limit.is_empty() {
            refusal = refusal.insert_header("x-codex-active-limit", active_limit);
        }
        Mock::given(method("POST"))
            .and(path("/codex/responses"))
            .respond_with(refusal)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/codex/usage"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(usage(0, now + i64::from(minutes) * 60)),
            )
            .expect(1)
            .mount(&server)
            .await;
        let mut stream = provider
            .execute(
                planned_request("openai", http_generate_operation()),
                context("req_usage_window", CancellationToken::new()),
            )
            .await
            .unwrap();
        let failure = loop {
            if let Err(error) = stream.next().await.expect("quota refusal") {
                break error;
            }
        };
        assert_eq!(failure.kind(), ProviderErrorKind::QuotaExhausted);
        let denied = store.account(id).unwrap().quota();
        assert_eq!(denied.evidence(), Some(QuotaEvidence::UsageLimitReached));
        assert_eq!(denied.reset_at(), None);
        assert_eq!(
            denied.limit_window_minutes(),
            (active_limit != "spark").then_some(minutes)
        );

        let summary = quota.synchronize().await.unwrap();
        assert_eq!(
            summary.updated,
            u64::from(recovers),
            "{minutes}/{other_minutes} {other_used} {active_limit}"
        );
        assert_eq!(store.account(id).unwrap().quota().is_exhausted(), !recovers);
    }
}
