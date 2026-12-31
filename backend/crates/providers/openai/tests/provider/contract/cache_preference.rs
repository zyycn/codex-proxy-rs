//! 无显式会话时，选号提示的优先级、隔离边界与完整历史要求

use super::*;

#[tokio::test]
async fn client_headers_select_accounts_without_creating_codex_sessions() {
    use gateway_core::account::AccountAffinity::{Preferred, Strict};
    use gateway_protocol::chat_completions::CHAT_PROTOCOL;

    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_affinity").await;
    let affinity = Arc::new(MemorySessionAffinity::default());
    let provider = provider_with_affinity(&store, affinity.clone());
    let select =
        async |protocol: &str, mode, session: &str, x_session: &str, conversation: &str| {
            let before = affinity.lookup_keys().len();
            let body = if protocol == CHAT_PROTOCOL {
                json!({"model":"gpt-5.4","messages":[{"role":"user","content":"next turn"}]})
            } else {
                json!({"model":"gpt-5.4","input":"hello","prompt_cache_key":"shared"})
            };
            let payload = ProtocolPayload::json_object(protocol, body.as_object().unwrap().clone())
                .unwrap()
                .with_context(Map::from_iter([
                    ("session_id".into(), json!(session)),
                    (
                        "opaque_request_headers".into(),
                        json!([
                            ["session-id", STANDARD.encode(session)],
                            ["X-Session-ID", STANDARD.encode(x_session)],
                            ["X-Conversation-ID", STANDARD.encode(conversation)]
                        ]),
                    ),
                ]));
            let operation = Operation::Generate(GenerateRequest::from_protocol_payload(payload));
            let attempt = session_binding::context_with_affinity_policy(
                "req_header_preference",
                contract_account_scope(),
                account_policy().with_account_affinity(mode),
            );
            drop(
                provider
                    .clone()
                    .execute(planned_request("openai", operation), attempt)
                    .await
                    .unwrap(),
            );
            affinity.lookup_keys().get(before).cloned()
        };

    let conversation = select("openai", Strict, "", "  ", "one").await.unwrap();
    assert_eq!(
        select(CHAT_PROTOCOL, Preferred, "", "", "one").await,
        Some(conversation.clone())
    );
    assert_ne!(
        select("openai", Strict, "", "", "two").await.unwrap(),
        conversation
    );
    let session = select("openai", Strict, "", "one", "two").await.unwrap();
    assert_ne!(session, conversation);
    assert_eq!(
        select(CHAT_PROTOCOL, Strict, "", "one", "three").await,
        Some(session.clone())
    );
    let native = select("openai", Strict, "one", "one", "two").await.unwrap();
    assert_ne!(native, session);
    assert_eq!(
        select("openai", Strict, "one", "two", "").await,
        Some(native)
    );
}

#[tokio::test]
async fn explicit_session_headers_keep_migration_protection_even_with_a_cache_key() {
    use gateway_core::account::AccountAffinity::{Preferred, Strict};

    for header in ["X-Session-ID", "X-Conversation-ID"] {
        let store = Arc::new(MemoryAccountStore::default());
        create_account(&store, "acct_subagent_a").await;
        let provider = provider_with_affinity(&store, Arc::new(MemorySessionAffinity::default()));
        let body = json!({"input":"hello", "prompt_cache_key":"shared"});
        let payload = ProtocolPayload::json_object("openai", body.as_object().unwrap().clone())
            .unwrap()
            .with_context(Map::from_iter([(
                "opaque_request_headers".into(),
                json!([[header, STANDARD.encode("same-session")]]),
            )]));
        let select = |mode| {
            let operation =
                Operation::Generate(GenerateRequest::from_protocol_payload(payload.clone()));
            provider.clone().execute(
                planned_request("openai", operation),
                session_binding::context_with_affinity_policy(
                    "req_header_loss",
                    contract_account_scope(),
                    account_policy()
                        .with_account_affinity(mode)
                        .with_migrate_session_on_account_loss(false),
                ),
            )
        };
        let primary = select(Preferred)
            .await
            .unwrap()
            .metadata()
            .account_id()
            .unwrap()
            .clone();
        store.set_enabled(&primary, false).await.unwrap();
        create_account(&store, "acct_subagent_b").await;
        for mode in [Preferred, Strict] {
            let error = select(mode)
                .await
                .err()
                .expect("session migration is disabled");
            assert_eq!(error.kind(), ProviderErrorKind::SessionPolicyRestricted);
            assert_eq!(error.send_state(), UpstreamSendState::NotSent);
        }
    }
}

#[tokio::test]
async fn empty_previous_response_id_cannot_become_a_cache_preference() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_affinity").await;
    let affinity = Arc::new(MemorySessionAffinity::default());
    let provider = provider_with_affinity(&store, affinity.clone());
    let body = json!({"prompt_cache_key":"client-hint","input":"hello","previous_response_id":""});
    let payload =
        ProtocolPayload::json_object("openai", body.as_object().unwrap().clone()).unwrap();
    let operation = Operation::Generate(GenerateRequest::from_protocol_payload(payload));
    let attempt = session_binding::context_with_affinity_policy(
        "req_empty_response_id",
        contract_account_scope(),
        account_policy(),
    );
    let error = provider
        .execute(
            planned_request_for_model("openai", operation, "gpt-5.4"),
            attempt,
        )
        .await
        .err()
        .expect("an unbound continuation cannot be sent");
    assert_eq!(
        error.kind(),
        ProviderErrorKind::ContinuationRecoveryRequired
    );
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
    assert!(affinity.lookup_keys().is_empty());
}

#[tokio::test]
async fn cache_preference_keys_follow_client_hints_or_the_opening_messages() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_affinity").await;
    let affinity = Arc::new(MemorySessionAffinity::default());
    let provider = provider_with_affinity(&store, affinity.clone());

    let select = async |client: &str, model: &str, body: serde_json::Value| {
        let before = affinity.lookup_keys().len();
        let attempt = AttemptContext::new(
            RequestAttemptContext::new(
                ModelRequestId::new("req_cache_key").unwrap(),
                ClientApiKeyId::new(client).unwrap(),
            ),
            NonZeroU32::MIN,
            SystemTime::now() + Duration::from_secs(5),
            account_policy(),
            AccountAttemptContext::new(BTreeSet::new(), None, None)
                .with_account_scope(contract_account_scope()),
            None,
            CancellationToken::new(),
        );
        let payload =
            ProtocolPayload::json_object("openai", body.as_object().unwrap().clone()).unwrap();
        drop(
            provider
                .clone()
                .execute(
                    planned_request_for_model(
                        "openai",
                        Operation::Generate(GenerateRequest::from_protocol_payload(payload)),
                        model,
                    ),
                    attempt,
                )
                .await
                .unwrap(),
        );
        affinity.lookup_keys().get(before).cloned()
    };

    let model = "gpt-5.4";
    // 选号使用映射后的上游模型，简写输入与显式消息共享偏好
    let shorthand = select("client_a", model, json!({"model":"alias","input":"hello"}))
        .await
        .unwrap();
    assert_eq!(
        select(
            "client_a",
            model,
            json!({"input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"hello"}]}]})
        )
        .await,
        Some(shorthand)
    );
    let opening = json!({"instructions":"be brief", "input":[{"role":"developer","content":"review"}, {"role":"user","content":"hello"}]});
    let key = select("client_a", model, opening.clone()).await.unwrap();
    let mut next = opening.clone();
    next["tools"] = json!([{"type":"function","name":"new_tool"}]);
    next["input"][1]["content"] =
        json!([{"type":"input_text","text":"hel"},{"type":"input_text","text":"lo"}]);
    next["input"]
        .as_array_mut()
        .unwrap()
        .push(json!({"role":"user","content":"next turn"}));
    assert_eq!(select("client_a", model, next).await.as_ref(), Some(&key));
    assert_ne!(
        select("client_b", model, opening.clone()).await.unwrap(),
        key
    );
    assert_ne!(
        select("client_a", "gpt-5.5", opening.clone())
            .await
            .unwrap(),
        key
    );
    for path in ["/instructions", "/input/0/content", "/input/1/content"] {
        let mut changed = opening.clone();
        *changed.pointer_mut(path).unwrap() = json!("different");
        assert_ne!(select("client_a", model, changed).await.unwrap(), key);
    }

    let chat_opening = json!({"input":[{"role":"system","content":"be brief"},{"role":"developer","content":"review"},{"role":"user","content":"hello"}]});
    assert_eq!(
        select("client_a", model, chat_opening).await.as_ref(),
        Some(&key)
    );

    let hinted = json!({"prompt_cache_key":"client-hint","input":"hello"});
    let cache = select("client_a", model, hinted.clone()).await.unwrap();
    assert_ne!(key, cache);
    assert_ne!(select("client_b", model, hinted).await.unwrap(), cache);
    assert_eq!(
        select(
            "client_a",
            model,
            json!({"prompt_cache_key":"client-hint", "input":"different"})
        )
        .await,
        Some(cache)
    );
    for input in [
        json!(" "),
        json!([{"role":"assistant","content":"partial history"},{"role":"user","content":"next"}]),
        json!([{"role":"user","content":[{"type":"input_image","image_url":"https://invalid.test/x"}]}]),
    ] {
        assert_eq!(
            select(
                "client_a",
                model,
                json!({"instructions":"shared", "input":input})
            )
            .await,
            None
        );
    }
}

#[tokio::test]
async fn cached_account_and_cache_migration_do_not_identify_a_session_owner() {
    use gateway_core::account::AccountRelation::Unknown;

    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_subagent_a").await;
    let affinity = Arc::new(MemorySessionAffinity::default());
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(CAPTURE_COMPLETED_SSE),
        )
        .expect(3)
        .mount(&server)
        .await;
    let provider = provider_with_affinity_and_base_url(&store, affinity.clone(), server.uri());
    let observations = Arc::new(outbound::AccountObservations::default());
    for id in ["first", "hit", "migrate"] {
        if id == "migrate" {
            store
                .set_enabled(&ProviderAccountId::new("acct_subagent_a").unwrap(), false)
                .await
                .unwrap();
            create_account(&store, "acct_subagent_b").await;
        }
        let body = json!({"input":"hello","prompt_cache_key":"shared"});
        let payload = ProtocolPayload::json_object("openai", body.as_object().unwrap().clone())
            .unwrap()
            .with_context(Map::from_iter([("use_websocket".into(), json!(false))]));
        let operation = Operation::Generate(GenerateRequest::from_protocol_payload(payload));
        let mut stream = provider
            .clone()
            .execute(
                planned_request("openai", operation),
                observations.context(&format!("req_cache_{id}")),
            )
            .await
            .unwrap();
        while let Some(event) = stream.next().await {
            event.unwrap();
        }
    }
    assert_eq!(affinity.binding_count(), 1);
    observations.assert_relations(&[Unknown, Unknown, Unknown]);
}

#[tokio::test]
async fn cache_hints_can_change_accounts_when_session_migration_is_disabled() {
    use gateway_core::account::AccountAffinity::{Preferred, Strict};

    for mode in [Preferred, Strict] {
        for body in [
            json!({"input":"hello"}),
            json!({"input":"hello","prompt_cache_key":"same-prompt"}),
        ] {
            let store = Arc::new(MemoryAccountStore::default());
            create_account(&store, "acct_subagent_a").await;
            let affinity = Arc::new(MemorySessionAffinity::default());
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/codex/responses"))
                .and(wiremock::matchers::header(
                    "chatgpt-account-id",
                    "chatgpt-acct_subagent_b",
                ))
                .respond_with(
                    ResponseTemplate::new(200)
                        .insert_header("content-type", "text/event-stream")
                        .set_body_string(CAPTURE_COMPLETED_SSE),
                )
                .expect(2)
                .mount(&server)
                .await;
            let provider =
                provider_with_affinity_and_base_url(&store, affinity.clone(), server.uri());
            let policy = account_policy()
                .with_account_affinity(mode)
                .with_migrate_session_on_account_loss(false)
                .with_max_account_rotations(0);
            let payload = ProtocolPayload::json_object("openai", body.as_object().unwrap().clone())
                .unwrap()
                .with_context(Map::from_iter([("use_websocket".into(), json!(false))]));
            let select = |required| {
                let operation =
                    Operation::Generate(GenerateRequest::from_protocol_payload(payload.clone()));
                provider.clone().execute(
                    planned_request("openai", operation),
                    session_binding::affinity_attempt(
                        "req_cache_loss",
                        contract_account_scope(),
                        policy,
                        required,
                    ),
                )
            };
            let primary = ProviderAccountId::new("acct_subagent_a").unwrap();
            let spare = ProviderAccountId::new("acct_subagent_b").unwrap();
            // 首次点名探测不应为后续普通请求建立缓存偏好
            drop(select(Some(primary.clone())).await.unwrap());
            assert!(affinity.lookup_keys().is_empty());
            assert_eq!(affinity.binding_count(), 0);
            assert_eq!(
                select(None).await.unwrap().metadata().account_id().unwrap(),
                &primary
            );
            let key = gateway_core::provider_ports::ProviderSessionAffinityKey::try_new(
                &affinity.lookup_keys()[0],
            )
            .unwrap();
            let provider_kind = ProviderKind::new("openai").unwrap();
            store.set_enabled(&primary, false).await.unwrap();
            create_account(&store, "acct_subagent_b").await;
            let error = select(Some(primary.clone()))
                .await
                .err()
                .expect("disabled account");
            assert_eq!(error.kind(), ProviderErrorKind::NoEligibleAccount);
            // 指定 B 只影响本次请求，普通请求随后才能把缓存偏好更新为 B
            for (required, expected) in [(Some(spare.clone()), &primary), (None, &spare)] {
                let mut stream = select(required).await.unwrap();
                while let Some(event) = stream.next().await {
                    event.unwrap();
                }
                assert_eq!(
                    affinity.load(&provider_kind, &key).await.unwrap().as_ref(),
                    Some(expected)
                );
            }
            server.verify().await;
        }
    }
}

#[tokio::test]
async fn cache_preference_storage_timeouts_follow_the_affinity_mode() {
    use gateway_core::account::AccountAffinity;

    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_affinity").await;
    for (mode, migrate) in [
        (AccountAffinity::Preferred, true),
        (AccountAffinity::Preferred, false),
        (AccountAffinity::Strict, true),
        (AccountAffinity::Strict, false),
    ] {
        for affinity in [
            MemorySessionAffinity::with_operation_delay(Duration::from_secs(1)),
            MemorySessionAffinity::with_initial_claim_barrier(2),
        ] {
            let affinity = Arc::new(affinity);
            let server = MockServer::start().await;
            let provider =
                provider_with_affinity_and_base_url(&store, affinity.clone(), server.uri());
            let result = provider
                .execute(
                    planned_request("openai", generate_operation()),
                    session_binding::context_with_affinity_policy(
                        "req_cache_store_timeout",
                        contract_account_scope(),
                        account_policy()
                            .with_account_affinity(mode)
                            .with_migrate_session_on_account_loss(migrate),
                    ),
                )
                .await;
            if mode == AccountAffinity::Preferred {
                assert_eq!(
                    result.unwrap().metadata().account_id().unwrap().as_str(),
                    "acct_affinity"
                );
            } else {
                let error = result.err().expect("strict mode requires binding storage");
                assert_eq!(error.send_state(), UpstreamSendState::NotSent);
            }
            assert_eq!(affinity.binding_count(), 0);
            assert!(server.received_requests().await.unwrap().is_empty());
        }
    }
}

#[tokio::test]
async fn round_robin_retains_the_assignment_when_a_cache_preference_cannot_be_saved() {
    use gateway_core::account::{AccountAffinity, AccountSelectionPolicy, RotationStrategy};
    use gateway_core::provider_ports::ProviderSessionAffinityPort;

    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_affinity").await;
    let affinity = Arc::new(MemorySessionAffinity::with_initial_claim_barrier(2));
    let server = MockServer::start().await;
    let provider = provider_with_affinity_and_base_url(&store, affinity.clone(), server.uri());
    let attempt = session_binding::context_with_affinity_policy(
        "req_cache_rr",
        contract_account_scope(),
        AccountSelectionPolicy::new(RotationStrategy::RoundRobin, NonZeroU32::MIN)
            .with_account_affinity(AccountAffinity::Preferred),
    );
    let key = attempt.client_api_key_ref().clone();
    let result = provider
        .execute(planned_request("openai", generate_operation()), attempt)
        .await
        .unwrap();
    assert_eq!(
        result.metadata().account_id().unwrap().as_str(),
        "acct_affinity"
    );
    assert_eq!(affinity.binding_count(), 0);
    assert_eq!(
        affinity
            .round_robin_cursor(&ProviderKind::new("openai").unwrap(), &key)
            .await
            .unwrap(),
        1
    );
}

#[tokio::test]
async fn strict_cache_preference_waits_and_preserves_binding_on_rejected_waits() {
    use gateway_core::concurrency::ConcurrencyQueuePolicy;

    for (body, context) in [
        (json!({"input":"same opening"}), Map::new()),
        (
            json!({"input":[], "prompt_cache_key":"client-cache-key"}),
            Map::new(),
        ),
        (
            json!({"input":[]}),
            Map::from_iter([(
                "opaque_request_headers".into(),
                json!([["X-Conversation-ID", STANDARD.encode("conversation")]]),
            )]),
        ),
    ] {
        let payload = ProtocolPayload::json_object("openai", body.as_object().unwrap().clone())
            .unwrap()
            .with_context(context);
        for outcome in [
            "released",
            "timeout",
            "cancelled",
            "disabled",
            "queue_disabled",
        ] {
            let store = Arc::new(MemoryAccountStore::default());
            create_account(&store, "acct_subagent_a").await;
            let affinity = Arc::new(MemorySessionAffinity::default());
            let leases = Arc::new(TestLeaseCoordinator::default());
            let server = MockServer::start().await;
            let provider = provider_with_affinity_and_base_url_and_leases(
                &store,
                affinity.clone(),
                server.uri(),
                leases.clone(),
            );
            let policy = account_policy().with_queue(ConcurrencyQueuePolicy {
                max_waiting: u32::from(outcome != "queue_disabled"),
                timeout: Duration::from_millis(150),
            });
            let select = || {
                let operation =
                    Operation::Generate(GenerateRequest::from_protocol_payload(payload.clone()));
                provider.clone().execute(
                    planned_request("openai", operation),
                    session_binding::context_with_affinity_policy(
                        "req_strict_cache",
                        contract_account_scope(),
                        policy,
                    ),
                )
            };
            drop(select().await.unwrap());
            create_account(&store, "acct_subagent_b").await;
            let primary = ProviderAccountId::new("acct_subagent_a").unwrap();
            leases.busy_accounts.lock().unwrap().insert(primary.clone());

            let mut waiting = Box::pin(select());
            if outcome != "queue_disabled" {
                assert!(
                    timeout(Duration::from_millis(30), waiting.as_mut())
                        .await
                        .is_err()
                );
                // 原账号占满时，即使另一个账号空闲也不分流，排队满后仍保留绑定
                let full = select()
                    .await
                    .err()
                    .expect("one waiting slot is already occupied");
                assert_eq!(full.send_state(), UpstreamSendState::NotSent);
            }
            match outcome {
                "released" => leases.busy_accounts.lock().unwrap().clear(),
                "disabled" => store.set_enabled(&primary, false).await.unwrap(),
                "timeout" => {
                    let error = waiting.await.err().expect("strict queue timeout");
                    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
                    waiting = Box::pin(select());
                    leases.busy_accounts.lock().unwrap().clear();
                }
                "cancelled" => {
                    // 丢弃请求 future 必须释放等待位置，后续请求仍能等原账号
                    drop(waiting);
                    waiting = Box::pin(select());
                    assert!(
                        timeout(Duration::from_millis(30), waiting.as_mut())
                            .await
                            .is_err()
                    );
                    leases.busy_accounts.lock().unwrap().clear();
                }
                "queue_disabled" => {}
                _ => unreachable!(),
            }
            let expected = if matches!(outcome, "disabled" | "queue_disabled") {
                "acct_subagent_b"
            } else {
                "acct_subagent_a"
            };
            assert_eq!(
                waiting
                    .await
                    .unwrap()
                    .metadata()
                    .account_id()
                    .unwrap()
                    .as_str(),
                expected
            );
            leases.busy_accounts.lock().unwrap().clear();
            assert_eq!(
                select()
                    .await
                    .unwrap()
                    .metadata()
                    .account_id()
                    .unwrap()
                    .as_str(),
                expected
            );
            assert_eq!(affinity.binding_count(), 1);
            assert!(affinity.alias_ttls().is_empty());
            assert!(server.received_requests().await.unwrap().is_empty());
        }
    }
}
