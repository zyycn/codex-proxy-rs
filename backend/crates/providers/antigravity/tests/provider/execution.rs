//! 真实 Provider 的发送时机、画像、取消与错误诊断合同

use crate::{
    profile::{Selection, object},
    support::{Fixture, context, request},
};
use futures::{StreamExt, TryStreamExt};
use gateway_core::{
    account::{
        AccountSelectionPolicy, CredentialState, OpaqueProviderData, QuotaState, RotationStrategy,
    },
    engine::{
        AccountAttemptContext, AttemptContext, ModelRequestId, RequestAttemptContext,
        probe::AccountProbeTarget, provider::Provider,
    },
    error::ProviderErrorKind,
    lifecycle::CancellationToken,
    policy::ClientApiKeyId,
    routing::ProviderKind,
    upstream::UpstreamSendState,
};
use serde_json::json;
use std::{
    num::NonZeroU32,
    sync::atomic::Ordering,
    time::{Duration, SystemTime},
};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{body_partial_json, header, method, path},
};

pub(super) fn frozen_profile() -> OpaqueProviderData {
    Selection::parse(&object(json!({"client":"cli","platform":"linux","versionMode":"fixed","clientVersion":"1.5.14","arch":null}))).unwrap().resolve("9.9.9", None).frozen()
}

async fn released(fixture: &Fixture) {
    tokio::time::timeout(Duration::from_secs(1), async {
        while fixture.store.active_leases() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("stream releases its account lease");
}

#[tokio::test]
async fn returning_and_dropping_unpolled_stream_never_sends_and_releases_lease() {
    let upstream = MockServer::start().await;
    let fixture = Fixture::new(&upstream.uri());
    let stream = fixture
        .provider
        .clone()
        .execute(
            request(false),
            context(frozen_profile(), CancellationToken::new()),
        )
        .await
        .unwrap();
    assert_eq!(fixture.store.active_leases(), 1);
    assert!(upstream.received_requests().await.unwrap().is_empty());
    drop(stream);
    released(&fixture).await;
    assert!(upstream.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn reasoning_effort_uses_selected_experience_without_inventing_defaults() {
    use gateway_core::engine::provider::ProviderRequest;
    use gateway_core::operation::{GenerateRequest, Operation, ProtocolPayload};
    for (level, config, api_key, expected) in [
        (json!("LOW"), json!({}), false, Some("low")),
        (json!("XHIGH"), json!({}), false, Some("xhigh")),
        (
            json!("FUTURE_LEVEL"),
            json!({}),
            false,
            Some("future_level"),
        ),
        (json!(null), json!({}), false, None),
        (
            json!("LOW"),
            json!({"thinkingConfig":{"thinkingBudget":100}}),
            false,
            None,
        ),
        (
            json!("LOW"),
            json!({"thinkingConfig":{"thinkingLevel":"HIGH"}}),
            false,
            None,
        ),
        (json!("LOW"), json!({}), true, None),
    ] {
        let upstream = MockServer::start().await;
        let fixture = Fixture::new(&upstream.uri());
        if api_key {
            fixture.store.use_api_key(&upstream.uri());
        }
        {
            let mut catalog = fixture.store.primary().catalog.lock().unwrap();
            let (_, body) = catalog.as_mut().unwrap();
            let mut value: serde_json::Value = serde_json::from_slice(body).unwrap();
            value["models"]["fixture-model"]["generationConfig"] =
                json!({"thinkingConfig":{"thinkingLevel":level}});
            *body = serde_json::to_vec(&value).unwrap().into();
        }
        let original = request(false);
        let operation = Operation::Generate(GenerateRequest::from_protocol_payload(
            ProtocolPayload::json_object(
                "genai",
                json!({
                    "contents":[{"parts":[{"text":"hello"}]}], "generationConfig":config,
                })
                .as_object()
                .unwrap()
                .clone(),
            )
            .unwrap(),
        ));
        let stream = fixture
            .provider
            .clone()
            .execute(
                ProviderRequest::new(operation, original.candidate().clone()),
                context(frozen_profile(), CancellationToken::new()),
            )
            .await
            .unwrap();
        assert_eq!(stream.metadata().default_reasoning_effort(), expected);
        drop(stream);
        released(&fixture).await;
        assert!(upstream.received_requests().await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn polling_sends_the_frozen_profile_and_authorized_credential() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST")).and(path("/v1alpha:generateContent"))
        .and(header("authorization", "Bearer fixture-access"))
        .and(header("user-agent", "antigravity/cli/1.5.14 (aidev_client; os_type=linux; arch=amd64; auth_method=consumer)"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"responseId":"fixture-response","candidates":[{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}]})))
        .expect(1).mount(&upstream).await;
    let fixture = Fixture::new(&upstream.uri());
    let stream = fixture
        .provider
        .clone()
        .execute(
            request(false),
            context(frozen_profile(), CancellationToken::new()),
        )
        .await
        .unwrap();
    assert!(upstream.received_requests().await.unwrap().is_empty());
    let events = stream.try_collect::<Vec<_>>().await.unwrap();
    assert!(events.iter().any(|event| event.has_client_event()));
    released(&fixture).await;
}

#[tokio::test]
async fn cancellation_before_poll_does_not_send_or_leak_the_lease() {
    let upstream = MockServer::start().await;
    let fixture = Fixture::new(&upstream.uri());
    let cancellation = CancellationToken::new();
    let mut stream = fixture
        .provider
        .clone()
        .execute(
            request(false),
            context(frozen_profile(), cancellation.clone()),
        )
        .await
        .unwrap();
    cancellation.cancel();
    let error = stream.next().await.unwrap().expect_err("cancelled stream");
    assert_eq!(error.kind(), ProviderErrorKind::Cancelled);
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
    drop(stream);
    released(&fixture).await;
    assert!(upstream.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn upstream_rejections_preserve_status_without_exposing_sensitive_diagnostics() {
    for (status, kind, body, has_details) in [
        (
            401,
            ProviderErrorKind::Unauthorized,
            "upstream-sensitive rejection",
            true,
        ),
        (
            429,
            ProviderErrorKind::RateLimited,
            "upstream-sensitive throttle",
            true,
        ),
        (
            429,
            ProviderErrorKind::RateLimited,
            "access_token=fixture-access",
            false,
        ),
    ] {
        let upstream = MockServer::start().await;
        Mock::given(path("/v1alpha:generateContent"))
            .respond_with(ResponseTemplate::new(status).set_body_string(body))
            .expect(1)
            .mount(&upstream)
            .await;
        let fixture = Fixture::new(&upstream.uri());
        let stream = fixture
            .provider
            .clone()
            .execute(
                request(false),
                context(frozen_profile(), CancellationToken::new()),
            )
            .await
            .unwrap();
        let error = stream
            .try_collect::<Vec<_>>()
            .await
            .expect_err("upstream rejection");
        assert_eq!(error.kind(), kind);
        assert_eq!(fixture.store.expired.load(Ordering::SeqCst), status == 401);
        if status == 401 {
            // 未配置的令牌端点拒绝刷新，写回退避不能误判为已有新凭据
            assert!(!error.retries_same_account());
            assert!(
                fixture
                    .store
                    .primary()
                    .loaded
                    .lock()
                    .unwrap()
                    .account
                    .next_refresh_at()
                    .is_some()
            );
        }
        assert_eq!(error.upstream_status(), Some(status));
        assert_eq!(error.send_state(), UpstreamSendState::Sent);
        let ordinary = format!("{error:?} {error}");
        assert!(!ordinary.contains("upstream-sensitive"));
        assert!(!ordinary.contains("fixture-access"));
        let details = error.error_details().unwrap_or_default();
        assert_eq!(details.contains("upstream-sensitive"), has_details);
        assert!(!details.contains("fixture-access"));
        released(&fixture).await;
    }
}

#[tokio::test]
async fn overlapping_unauthorized_requests_reuse_one_rotation_and_retry_with_the_new_token() {
    let upstream = MockServer::start().await;
    let fixture = Fixture::new(&upstream.uri());
    Mock::given(path("/v1alpha:generateContent"))
        .and(header("authorization", "Bearer fixture-access"))
        .respond_with(ResponseTemplate::new(401))
        .expect(3)
        .mount(&upstream)
        .await;
    Mock::given(path("/token"))
        .and(wiremock::matchers::body_string_contains(
            "refresh_token=fixture-refresh",
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(100))
                .set_body_json(json!({
                    "access_token":"renewed","token_type":"Bearer","expires_in":3600
                })),
        )
        .expect(1)
        .mount(&upstream)
        .await;
    Mock::given(path("/v1alpha:generateContent"))
        .and(header("authorization", "Bearer renewed"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "candidates":[{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}]
        })))
        .expect(1)
        .mount(&upstream)
        .await;

    let id = fixture
        .store
        .primary()
        .loaded
        .lock()
        .unwrap()
        .account
        .id()
        .clone();
    let attempt = |recovered: bool, stream: bool| {
        let ctx = AttemptContext::new(
            RequestAttemptContext::new(
                ModelRequestId::new("req_fixture").unwrap(),
                ClientApiKeyId::new("key_fixture").unwrap(),
            )
            .with_request_profile(Some(frozen_profile())),
            NonZeroU32::MIN,
            SystemTime::now() + Duration::from_secs(30),
            AccountSelectionPolicy::new(RotationStrategy::Smart, NonZeroU32::new(3).unwrap()),
            AccountAttemptContext::new(Default::default(), recovered.then(|| id.clone()), None)
                .with_account_scope(fixture.store.account_scope())
                .with_credential_recovery_attempted(recovered),
            None,
            CancellationToken::new(),
        );
        fixture.provider.clone().execute(request(stream), ctx)
    };
    // 前两个拒绝并发到达，最后一个请求在续期提交后才返回旧版本的 401
    let first = attempt(false, false).await.unwrap();
    let second = attempt(false, false).await.unwrap();
    let late = attempt(false, false).await.unwrap();
    let (a, b) = futures::join!(
        first.try_collect::<Vec<_>>(),
        second.try_collect::<Vec<_>>()
    );
    for result in [a, b, late.try_collect::<Vec<_>>().await] {
        let error = result.unwrap_err();
        assert_eq!(error.upstream_status(), Some(401));
        assert!(error.replay_is_safe() && error.retries_same_account());
    }
    let events = attempt(true, false)
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert!(events.iter().any(|event| event.has_client_event()));
    Mock::given(path("/v1alpha:streamGenerateContent"))
        .and(header("authorization", "Bearer renewed"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            "data: {\"error\":{\"code\":401,\"status\":\"UNAUTHENTICATED\"}}\n\n",
            "text/event-stream",
        ))
        .expect(1)
        .mount(&upstream)
        .await;
    let rejected = attempt(true, true)
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap_err();
    assert_eq!(rejected.upstream_status(), Some(401));
    assert!(!rejected.retries_same_account());
    released(&fixture).await;
}

#[tokio::test]
async fn unauthorized_after_output_does_not_exchange_or_replay() {
    let upstream = MockServer::start().await;
    let fixture = Fixture::new(&upstream.uri());
    let body = format!(
        "data: {}\n\ndata: {}\n\n",
        json!({"candidates":[{"content":{"parts":[{"text":"partial"}]}}]}),
        json!({"error":{"code":401,"status":"UNAUTHENTICATED"}})
    );
    Mock::given(path("/v1alpha:streamGenerateContent"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
        .expect(1)
        .mount(&upstream)
        .await;
    let mut stream = fixture
        .provider
        .clone()
        .execute(
            request(true),
            context(frozen_profile(), CancellationToken::new()),
        )
        .await
        .unwrap();
    assert!(stream.try_next().await.unwrap().unwrap().has_client_event());
    let error = stream.try_next().await.unwrap_err();
    assert_eq!(error.upstream_status(), Some(401));
    assert!(!error.retries_same_account());
    assert_eq!(upstream.received_requests().await.unwrap().len(), 1);
}

fn diagnostic_context(target: AccountProbeTarget) -> AttemptContext {
    let request_context = RequestAttemptContext::new(
        ModelRequestId::new("req_probe").unwrap(),
        ClientApiKeyId::new("key_probe").unwrap(),
    );
    AttemptContext::new(
        request_context,
        NonZeroU32::MIN,
        SystemTime::now() + Duration::from_secs(5),
        AccountSelectionPolicy::new(RotationStrategy::Smart, NonZeroU32::MIN),
        AccountAttemptContext::diagnostic(Default::default(), target, None),
        None,
        CancellationToken::new(),
    )
}

async fn mock_license(upstream: &MockServer) {
    Mock::given(path("/v1alpha:fetchLicenses"))
        .and(header("authorization", "Bearer fixture-access"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"licenses":[{"userTier":"fixture-tier","tierDisplayName":"Fixture"}]}),
        ))
        .expect(1)
        .mount(upstream)
        .await;
}

#[tokio::test]
async fn catalog_metadata_and_groups_preserve_declared_members_for_generation() {
    use gateway_core::{
        engine::provider::ProviderRequest,
        operation::{GenerateRequest, Operation, ProtocolPayload},
        routing::{
            AgentModelListing, ConfigRevision, ProviderModel, PublicModelId, RoutingContext,
            RuntimeSnapshot,
        },
        settings::SettingsValues,
    };
    let upstream = MockServer::start().await;
    crate::support::projectless(&upstream).await;
    let fixture = Fixture::new(&upstream.uri());
    *fixture.store.primary().catalog.lock().unwrap() = None;
    Mock::given(path("/v1alpha:fetchConfig"))
        .respond_with(ResponseTemplate::new(200).set_body_json(crate::support::aicode_config(json!({
            "models": {
                "gemini-4-hydrogen-reasoned": {"modelId":"gemini-4-hydrogen","generationConfig":{"thinkingConfig":{"thinkingLevel":"MEDIUM"}},"displayName":"Hydrogen Medium","inputTokenLimit":1048576,"outputTokenLimit":65536,"supportedFeatures":["IMAGE_INPUT"],"tagDescription":"Leaving on Nov 30."},
                "gemini-4-hydrogen-high": {"modelId":"gemini-4-hydrogen","generationConfig":{"thinkingConfig":{"thinkingLevel":"HIGH"}},"displayName":"Hydrogen High","inputTokenLimit":900000,"outputTokenLimit":262144,"supportedFeatures":["IMAGE_INPUT"],"tagDescription":"Leaving on Nov 30."},
                "gemini-4-hydrogen-sonar": {"displayName":"Hydrogen Sonar"},
                "gemini-3.1-flash-image": {"displayName":"Image"}
            },
            "imageGenerationModelIds": ["gemini-3.1-flash-image"],
            "agentModelSorts": [{"groups": [
                {"modelIds":["gemini-4-hydrogen-reasoned"]},
                {"modelIds":["gemini-4-hydrogen-high","gemini-4-hydrogen-reasoned","absent"]}
            ]}]
        }))))
        .expect(1)
        .mount(&upstream)
        .await;
    fixture
        .catalog
        .reconcile(&CancellationToken::new())
        .await
        .unwrap();
    let kind = ProviderKind::new("antigravity").unwrap();
    let models = fixture.provider.query_model_capabilities().await.unwrap();
    assert_eq!(models.len(), 5);
    let group = models
        .iter()
        .find(|model| model.upstream_model().as_str() == "gemini-4-hydrogen")
        .unwrap();
    assert!(models.iter().all(|entry| entry.presentation().is_none()));
    let snapshot = RuntimeSnapshot::new(
        ConfigRevision::new(1).unwrap(),
        SettingsValues::new(2, "smart", Default::default(), None, None),
        vec![kind.clone()],
        models
            .iter()
            .map(|model| {
                ProviderModel::new(
                    kind.clone(),
                    model.upstream_model().clone(),
                    model.capabilities().clone(),
                )
            })
            .collect(),
        vec![],
    )
    .unwrap();
    let discovery = Operation::Generate(
        GenerateRequest::from_protocol_payload(
            ProtocolPayload::json_object("genai", Default::default()).unwrap(),
        )
        .requiring_native_protocol(),
    );
    let entries = snapshot.model_metadata_for_operation(&fixture.store.account_scope(), &discovery);
    assert_eq!(
        entries
            .iter()
            .map(|entry| (
                entry.model.as_str(),
                &entry.sources[0].metadata.unwrap().agent_listing,
            ))
            .collect::<Vec<_>>(),
        [
            (
                "gemini-3.1-flash-image",
                &AgentModelListing::Listed {
                    order: 2,
                    display_name: "Image".into(),
                }
            ),
            (
                "gemini-4-hydrogen-high",
                &AgentModelListing::Listed {
                    order: 1,
                    display_name: "Hydrogen High".into(),
                }
            ),
            (
                "gemini-4-hydrogen-reasoned",
                &AgentModelListing::Listed {
                    order: 0,
                    display_name: "Hydrogen Medium".into(),
                }
            ),
            ("gemini-4-hydrogen-sonar", &AgentModelListing::Hidden),
        ]
    );
    for stream in [false, true] {
        let response =
            json!({"candidates":[{"content":{"parts":[{"text":"OK"}]},"finishReason":"STOP"}]});
        let path_name = if stream {
            "/v1alpha:streamGenerateContent"
        } else {
            "/v1alpha:generateContent"
        };
        let template = if stream {
            ResponseTemplate::new(200)
                .set_body_raw(format!("data: {response}\n\n"), "text/event-stream")
        } else {
            ResponseTemplate::new(200).set_body_json(response)
        };
        Mock::given(path(path_name))
            .and(body_partial_json(json!({"aicode":{"experience":"gemini-4-hydrogen-reasoned"},"entitlement":{"userTier":"fixture-tier"},"generationConfig":{"maxOutputTokens":65536,"thinkingConfig":{"thinkingLevel":"MEDIUM","includeThoughts":true}}})))
            .respond_with(template).expect(1).mount(&upstream).await;
        let body = json!({"contents":[{"role":"user","parts":[{"text":"Reply only OK."}]}],"generationConfig":{"maxOutputTokens":65536,"thinkingConfig":{"thinkingLevel":"MEDIUM","includeThoughts":true}}});
        let operation = Operation::Generate(
            GenerateRequest::from_protocol_payload(
                ProtocolPayload::json_object("genai", body.as_object().unwrap().clone())
                    .unwrap()
                    .with_context(json!({"stream":stream}).as_object().unwrap().clone()),
            )
            .requiring_native_protocol(),
        );
        let plan = snapshot
            .plan(
                &PublicModelId::new("gemini-4-hydrogen").unwrap(),
                &operation,
                fixture.store.account_scope(),
                &RoutingContext::default(),
            )
            .unwrap();
        let request = ProviderRequest::new(operation, plan.candidates()[0].clone());
        let events = fixture
            .provider
            .clone()
            .execute(request, context(frozen_profile(), CancellationToken::new()))
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        assert!(events.iter().any(|event| event.has_client_event()));
        released(&fixture).await;
    }
    Mock::given(path("/v1alpha:streamGenerateContent"))
        .and(body_partial_json(json!({"aicode":{"experience":"gemini-4-hydrogen-high"},"contents":[
            {"role":"user","parts":[{"inlineData":{"mimeType":"image/png","data":"AA=="}}]},
            {"role":"model","parts":[{"functionCall":{"name":"capture","id":"c","args":{}}}]},
            {"role":"user","parts":[{"functionResponse":{"name":"capture","id":"c","response":{"output":"ok"},"parts":[{"inlineData":{"mimeType":"image/png","data":"AQ=="}}]}}]}
        ]})))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"OK\"}]},\"finishReason\":\"STOP\"}]}\n\n",
            "text/event-stream",
        )).expect(1).mount(&upstream).await;
    let body = json!({"model":group.upstream_model().as_str(),"stream":true,"messages":[
        {"role":"user","content":[{"type":"image_url","image_url":{"url":"data:image/png;base64,AA=="}}]},
        {"role":"assistant","tool_calls":[{"id":"c","type":"function","function":{"name":"capture","arguments":"{}"}}]},
        {"role":"tool","tool_call_id":"c","content":[{"type":"text","text":"ok"},{"type":"image_url","image_url":{"url":"data:image/png;base64,AQ=="}}]}
    ],"reasoning_effort":"high"});
    let operation = Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object("chat_completions", body.as_object().unwrap().clone())
            .unwrap(),
    ));
    let plan = snapshot
        .plan(
            &PublicModelId::new(group.upstream_model().as_str()).unwrap(),
            &operation,
            fixture.store.account_scope(),
            &RoutingContext::default(),
        )
        .unwrap();
    let events = fixture
        .provider
        .clone()
        .execute(
            ProviderRequest::new(operation, plan.candidates()[0].clone()),
            context(frozen_profile(), CancellationToken::new()),
        )
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert!(
        events
            .iter()
            .flat_map(|event| event.canonical_facts())
            .any(|fact| matches!(fact, gateway_core::event::GatewayEvent::Completed(_)))
    );
    released(&fixture).await;
}

#[tokio::test]
async fn disabled_account_probe_uses_its_own_license_on_first_poll() {
    let upstream = MockServer::start().await;
    crate::support::projectless(&upstream).await;
    mock_license(&upstream).await;
    Mock::given(path("/v1alpha:generateContent"))
        .and(header("authorization", "Bearer fixture-access"))
        .and(body_partial_json(json!({"aicode":{"experience":"fixture-model"},"entitlement":{"userTier":"fixture-tier"}})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"candidates":[{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}]})))
        .expect(1).mount(&upstream).await;
    let fixture = Fixture::new(&upstream.uri());
    {
        let mut loaded = fixture.store.primary().loaded.lock().unwrap();
        loaded.account = loaded.account.clone().with_profile(None, None, None);
    }
    let selected = {
        let mut loaded = fixture.store.primary().loaded.lock().unwrap();
        loaded.account = loaded.account.clone().with_account_facts(
            false,
            CredentialState::Ready,
            QuotaState::unknown(),
            None,
            None,
        );
        loaded.account.id().clone()
    };
    fixture.store.primary().catalog.lock().unwrap().take();
    assert!(
        fixture
            .provider
            .query_model_capabilities()
            .await
            .unwrap()
            .is_empty()
    );
    let ordinary = fixture
        .provider
        .clone()
        .execute(
            request(false),
            context(frozen_profile(), CancellationToken::new()),
        )
        .await;
    assert!(matches!(ordinary, Err(error) if error.kind() == ProviderErrorKind::NoEligibleAccount));

    let stream = fixture
        .provider
        .clone()
        .execute(
            request(false),
            diagnostic_context(AccountProbeTarget::ConnectionTest(selected.clone())),
        )
        .await
        .unwrap();
    assert_eq!(stream.metadata().provider_account_id(), &selected);
    assert_eq!(fixture.store.active_leases(), 1);
    assert!(upstream.received_requests().await.unwrap().is_empty());
    let events = stream.try_collect::<Vec<_>>().await.unwrap();
    assert!(events.iter().any(|event| event.has_client_event()));
    released(&fixture).await;
}

#[tokio::test]
async fn connection_probe_reports_google_rejection_without_verification_links() {
    let details = json!([{
        "@type": "type.googleapis.com/google.rpc.ErrorInfo",
        "reason": "VALIDATION_REQUIRED",
        "metadata": {"validation_error_message": "Complete SMS verification.", "validation_url": "https://accounts.example.test/verify?nonce=private"}
    }]);
    for (status, body, reason, message) in [
        (401, json!({}), None, None),
        (
            403,
            json!({"error":{"status":"PERMISSION_DENIED","message":"Access denied."}}),
            None,
            Some("Access denied."),
        ),
        (
            403,
            json!({"error":{"status":"PERMISSION_DENIED","message":"Verify your account to continue.","details":details}}),
            Some("VALIDATION_REQUIRED"),
            Some("Complete SMS verification."),
        ),
        (
            403,
            json!({"error":{"message":"fixture-access","details":details}}),
            None,
            None,
        ),
    ] {
        let upstream = MockServer::start().await;
        crate::support::projectless(&upstream).await;
        Mock::given(path("/v1alpha:fetchLicenses"))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .expect(1)
            .mount(&upstream)
            .await;
        let fixture = Fixture::new(&upstream.uri());
        {
            let mut loaded = fixture.store.primary().loaded.lock().unwrap();
            loaded.account = loaded.account.clone().with_profile(None, None, None);
        }
        let account = fixture
            .store
            .primary()
            .loaded
            .lock()
            .unwrap()
            .account
            .id()
            .clone();
        let error = fixture
            .provider
            .clone()
            .execute(
                request(false),
                diagnostic_context(AccountProbeTarget::ConnectionTest(account)),
            )
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .expect_err("Google rejected the project lookup");
        assert_eq!(error.upstream_status(), Some(status));
        let visible = error.client_visible_upstream_error();
        assert_eq!(visible.and_then(|e| e.code()), reason);
        assert_eq!(visible.map(|e| e.message()), message);
        assert_eq!(
            visible.and_then(|e| e.error_type()),
            message.map(|_| "PERMISSION_DENIED")
        );
        assert!(error.client_visible_upstream_response().is_none());
        released(&fixture).await;
    }
}

#[tokio::test]
async fn recovery_probe_does_not_mutate_credentials_cooldowns_or_scheduling_feedback() {
    for (status, kind) in [
        (401, ProviderErrorKind::Unauthorized),
        (403, ProviderErrorKind::PermissionDenied),
        (429, ProviderErrorKind::RateLimited),
    ] {
        let upstream = MockServer::start().await;
        crate::support::projectless(&upstream).await;
        mock_license(&upstream).await;
        Mock::given(path("/v1alpha:generateContent"))
            .and(body_partial_json(json!({"entitlement":{"userTier":"fixture-tier"}})))
            .respond_with(ResponseTemplate::new(status).insert_header("retry-after", "30").set_body_json(if status == 403 {json!({"error":{"code":403,"status":"PERMISSION_DENIED","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"VALIDATION_REQUIRED"}]}})} else {json!({})}))
            .expect(1)
            .mount(&upstream)
            .await;
        let fixture = Fixture::new(&upstream.uri());
        {
            let mut loaded = fixture.store.primary().loaded.lock().unwrap();
            loaded.account = loaded.account.clone().with_profile(None, None, None);
        }
        let account = fixture
            .store
            .primary()
            .loaded
            .lock()
            .unwrap()
            .account
            .id()
            .clone();
        let probe = diagnostic_context(AccountProbeTarget::FreezeRecovery(account.clone()));
        let stream = fixture
            .provider
            .clone()
            .execute(request(false), probe)
            .await
            .unwrap();
        let error = stream.try_collect::<Vec<_>>().await.unwrap_err();
        assert_eq!(error.kind(), kind);
        assert_eq!(error.upstream_status(), Some(status));
        assert!(!fixture.store.expired.load(Ordering::SeqCst));
        assert!(fixture.store.cooldowns.lock().unwrap().is_empty());
        assert_eq!(
            fixture
                .store
                .primary()
                .loaded
                .lock()
                .unwrap()
                .account
                .credential_state(),
            CredentialState::Ready
        );
        assert_eq!(
            fixture
                .feedback
                .scheduling_signals(&ProviderKind::new("antigravity").unwrap(), &account),
            (None, None)
        );
        released(&fixture).await;
    }
}

#[tokio::test]
async fn native_json_and_sse_meter_final_usage_with_requested_model_prices() {
    use gateway_core::{
        engine::{ModelRequestId, RequestAttemptContext},
        event::{EventSequenceValidator, GatewayEvent},
        policy::ClientApiKeyId,
    };
    use std::{collections::BTreeMap, sync::Arc};

    for streaming in [false, true] {
        let upstream = MockServer::start().await;
        let response = json!({
            "modelVersion": "different-returned-version",
            "candidates": [{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}],
            "usageMetadata": {
                "promptTokenCount":100,"toolUsePromptTokenCount":10,
                "cachedContentTokenCount":20,"candidatesTokenCount":10,
                "thoughtsTokenCount":30,"totalTokenCount":150
            }
        });
        let (route, body, content_type) = if streaming {
            (
                "/v1alpha:streamGenerateContent",
                format!(
                    "data: {}\n\ndata: {}\n\n",
                    json!({"usageMetadata":{"promptTokenCount":100,"candidatesTokenCount":6,"thoughtsTokenCount":10}}),
                    json!(response)
                ),
                "text/event-stream",
            )
        } else {
            (
                "/v1alpha:generateContent",
                json!(response).to_string(),
                "application/json",
            )
        };
        Mock::given(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, content_type))
            .expect(1)
            .mount(&upstream)
            .await;
        let fixture = Fixture::new(&upstream.uri());
        let attempt = RequestAttemptContext::new(
            ModelRequestId::new("req_fixture").unwrap(),
            ClientApiKeyId::new("key_fixture").unwrap(),
        )
        .with_request_profile(Some(frozen_profile()))
        .with_pricing(Arc::new(BTreeMap::from([(
            "antigravity".into(),
            BTreeMap::from([("fixture-model".into(), crate::billing_tests::pricing())]),
        )])));
        let events = fixture
            .provider
            .clone()
            .execute(
                request(streaming),
                crate::support::context_with_request(attempt, CancellationToken::new()),
            )
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        let mut validator = EventSequenceValidator::default();
        let mut costs = Vec::new();
        let mut observed = None;
        for fact in events.iter().flat_map(|event| event.canonical_facts()) {
            validator.observe(fact).unwrap();
            match fact {
                GatewayEvent::CalculatedCost(cost) => costs.push(cost),
                GatewayEvent::Usage(usage) => observed = Some(usage),
                _ => {}
            }
        }
        assert_eq!(costs.len(), 1);
        assert_eq!(costs[0].total().amount().canonical(), "0.000765");
        let recalculated = crate::billing::calculate(
            "unknown-model",
            observed.unwrap(),
            Some(&crate::billing_tests::pricing()),
        )
        .unwrap();
        assert_eq!(costs[0].total(), recalculated.total_amount());
        assert_eq!(observed.unwrap().cached_input_tokens, Some(20));
        assert_eq!(observed.unwrap().total_tokens, Some(150));
        assert_eq!(observed.unwrap().reasoning_output_tokens, Some(30));
        assert_eq!(observed.unwrap().output_tokens, Some(40));
        released(&fixture).await;
    }
}

#[tokio::test]
async fn rate_limit_feedback_uses_model_scope_and_the_full_upstream_retry_delay() {
    let upstream = MockServer::start().await;
    Mock::given(path("/v1alpha:generateContent")).respond_with(ResponseTemplate::new(429)
        .insert_header("retry-after", "2")
        .set_body_json(json!({"error":{"code":429,"status":"RESOURCE_EXHAUSTED","details":[{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"90000.125s"}]}})))
        .expect(1).mount(&upstream).await;
    let fixture = Fixture::new(&upstream.uri());
    let started = std::time::SystemTime::now();
    let stream = fixture
        .provider
        .clone()
        .execute(
            request(false),
            context(frozen_profile(), CancellationToken::new()),
        )
        .await
        .unwrap();
    let error = stream.try_collect::<Vec<_>>().await.unwrap_err();
    assert_eq!(error.retry_after(), Some(Duration::from_millis(90_000_125)));
    {
        let values = fixture.store.cooldowns.lock().unwrap();
        assert_eq!(values.len(), 1);
        assert_eq!(
            values[0].scope(),
            &gateway_core::provider_ports::ProviderCooldownScope::upstream_model(
                gateway_core::routing::UpstreamModelId::new("fixture-model").unwrap()
            )
        );
        assert!(values[0].until() >= started + Duration::from_secs(90_000));
    }
    released(&fixture).await;
    assert!(!fixture.store.expired.load(Ordering::SeqCst));
    let blocked = fixture
        .provider
        .clone()
        .execute(
            request(false),
            context(frozen_profile(), CancellationToken::new()),
        )
        .await;
    assert!(matches!(blocked, Err(e) if e.kind() == ProviderErrorKind::NoEligibleAccount));
}

#[tokio::test]
async fn other_native_harnesses_are_rejected_without_synthetic_prewarm_or_account_selection() {
    use gateway_core::{
        engine::provider::ProviderRequest,
        operation::{GenerateRequest, Operation, ProtocolPayload},
    };
    let upstream = MockServer::start().await;
    let fixture = Fixture::new(&upstream.uri());
    for (protocol, body) in [
        (
            "openai",
            json!({"model":"fixture-model","generate":false,"input":[]}),
        ),
        (
            "openai",
            json!({"model":"fixture-model","previous_response_id":"foreign","input":[]}),
        ),
        (
            "anthropic",
            json!({"model":"fixture-model","messages":[{"role":"user","content":"hello"}]}),
        ),
    ] {
        let operation = Operation::Generate(GenerateRequest::from_protocol_payload(
            ProtocolPayload::json_object(protocol, body.as_object().unwrap().clone()).unwrap(),
        ));
        assert!(
            fixture
                .provider
                .local_websocket_prewarm(&operation, &ModelRequestId::new("req_foreign").unwrap())
                .is_none()
        );
        let error = fixture
            .provider
            .clone()
            .execute(
                ProviderRequest::new(operation, request(false).candidate().clone()),
                context(frozen_profile(), CancellationToken::new()),
            )
            .await
            .err()
            .expect("foreign native harness cannot be translated");
        assert_eq!(error.kind(), ProviderErrorKind::Unsupported);
        assert_eq!(error.send_state(), UpstreamSendState::NotSent);
        assert!(error.continuation_recovery_disposition().is_none());
    }
    assert!(upstream.received_requests().await.unwrap().is_empty());
    assert_eq!(fixture.store.scheduling_reads.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.store.active_leases(), 0);
}

#[tokio::test]
async fn chat_direct_genai_keeps_json_sse_usage_and_releases_the_native_lease() {
    use gateway_core::{
        engine::{execution::ClientTransport, provider::ProviderRequest},
        event::GatewayEvent,
        operation::{GenerateRequest, Operation, ProtocolPayload},
    };
    let upstream = MockServer::start().await;
    Mock::given(method("POST")).and(path("/v1alpha:streamGenerateContent"))
        .and(body_partial_json(json!({"contents":[{"role":"user","parts":[{"text":"hello"}]}]})))
        .respond_with(ResponseTemplate::new(200).set_body_raw(concat!(
            "data: {\"responseId\":\"r\",\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}\n\n",
            "data: {\"usageMetadata\":{\"promptTokenCount\":7,\"candidatesTokenCount\":2}}\n\n"
        ),"text/event-stream")).expect(1).mount(&upstream).await;
    Mock::given(method("POST")).and(path("/v1alpha:generateContent"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "responseId":"r","candidates":[{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":7,"candidatesTokenCount":2}
        }))).expect(1).mount(&upstream).await;
    for streaming in [false, true] {
        let fixture = Fixture::new(&upstream.uri());
        let mut body = json!({"model":"fixture-model","stream":streaming,"messages":[{"role":"user","content":"hello"}],"max_completion_tokens":100,"reasoning_effort":"high","temperature":0.3,"top_p":0.8,"tools":[{"type":"function","function":{"name":"pwd","parameters":{"type":"object"}}}],"tool_choice":"required","response_format":{"type":"json_schema","json_schema":{"name":"result","schema":{"type":"object"}}}});
        body["stop"] = json!(["END", " STOP"]);
        body["messages"].as_array_mut().unwrap().insert(
            0,
            json!({"role":"system","content":"Preserve the caller's project rules."}),
        );
        if streaming {
            body["stream_options"] = json!({"include_usage":true});
        }
        let operation = Operation::Generate(GenerateRequest::from_protocol_payload(
            ProtocolPayload::json_object("chat_completions", body.as_object().unwrap().clone())
                .unwrap(),
        ));
        let selection = Selection {
            system_prompt: Some("Frozen AGY prompt".into()),
            ..Default::default()
        };
        let profile = fixture
            .provider
            .resolve_request_profile(&selection.configuration())
            .unwrap();
        let request_context = RequestAttemptContext::new(
            ModelRequestId::new("req_chat").unwrap(),
            ClientApiKeyId::new("key_fixture").unwrap(),
        )
        .with_request_profile(Some(profile))
        .with_prompt_rewrite_rules(if streaming {
            gateway_core::settings::prompt_rewrite::CompiledPromptRewrite::new(
                serde_json::from_value(
                    json!([{"name":"客户端规则","matchMode":"regex", "pattern":"(?i)Preserve","replacement":"Apply"}]),
                )
                .unwrap(),
            )
            .unwrap()
            .for_provider(&ProviderKind::new("antigravity").unwrap())
        } else {
            None
        })
        .with_middleware(
            None,
            Default::default(),
            "chat_completions".to_owned(),
            if streaming {
                ClientTransport::HttpSse
            } else {
                ClientTransport::HttpJson
            },
        );
        let mut stream = fixture
            .provider
            .clone()
            .execute(
                ProviderRequest::new(operation, request(false).candidate().clone()),
                crate::support::context_with_request(request_context, CancellationToken::new()),
            )
            .await
            .unwrap();
        let mut accumulator = gateway_protocol::chat_completions::ChatAccumulator::default();
        let mut result = None;
        let mut terminal_count = 0;
        while let Some(event) = stream.next().await {
            let event = event.unwrap();
            let terminal = event
                .canonical_facts()
                .iter()
                .any(|fact| matches!(fact, GatewayEvent::Completed(_)));
            for event in stream.translate_native_response(event, terminal).unwrap() {
                assert!(!event.prefers_websocket_reconnect());
                assert!(event.session_update().is_none());
                terminal_count += usize::from(
                    event
                        .canonical_facts()
                        .iter()
                        .any(|fact| matches!(fact, GatewayEvent::Completed(_))),
                );
                if let Some(wire) = event.wire_event() {
                    assert_eq!(wire.protocol(), "chat_completions");
                    if streaming {
                        accumulator.push(wire.data()).unwrap();
                    } else {
                        result = Some(
                            serde_json::from_slice::<serde_json::Value>(
                                wire.raw_json_body().unwrap(),
                            )
                            .unwrap(),
                        );
                    }
                }
            }
        }
        assert_eq!(terminal_count, 1);
        let result = result.unwrap_or_else(|| accumulator.finish().unwrap());
        assert_eq!(result["choices"][0]["message"]["content"], "ok");
        assert_eq!(result["choices"][0]["finish_reason"], "stop");
        assert_eq!(result["usage"]["prompt_tokens"], 7);
        assert_eq!(result["usage"]["completion_tokens"], 2);
        let sent = upstream.received_requests().await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&sent.last().unwrap().body).unwrap();
        assert!(body.get("input").is_none());
        assert_eq!(
            body["systemInstruction"]["parts"],
            json!([{"text": if streaming { "Apply the caller's project rules." } else { "Preserve the caller's project rules." }}])
        );
        assert_eq!(body["generationConfig"]["maxOutputTokens"], 100);
        assert_eq!(
            body["generationConfig"]["stopSequences"],
            json!(["END", " STOP"])
        );
        assert_eq!(
            body["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            24576
        );
        assert_eq!(body["toolConfig"]["functionCallingConfig"]["mode"], "ANY");
        assert_eq!(
            body["generationConfig"]["responseJsonSchema"],
            json!({"type":"object"})
        );
        drop(stream);
        released(&fixture).await;
    }
    upstream.verify().await;
}

#[tokio::test]
async fn chat_preserves_functions_without_inventing_generation_limits() {
    use gateway_core::{
        engine::provider::ProviderRequest,
        operation::{GenerateRequest, Operation, ProtocolPayload},
    };
    let upstream = MockServer::start().await;
    Mock::given(path("/v1alpha:streamGenerateContent"))
        .and(body_partial_json(json!({"tools":[{"functionDeclarations":[{"name":"pwd"}]}]})))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}\n\n",
            "text/event-stream",
        ))
        .expect(2).mount(&upstream).await;
    let function =
        json!({"type":"function","function":{"name":"pwd","parameters":{"type":"object"}}});
    for explicit_null_limit in [false, true] {
        let fixture = Fixture::new(&upstream.uri());
        let mut body = json!({"model":"fixture-model","stream":true,"messages":[{"role":"user","content":"hello"}],"tools":[function]});
        if explicit_null_limit {
            body["max_completion_tokens"] = json!(null);
        }
        let operation = Operation::Generate(GenerateRequest::from_protocol_payload(
            ProtocolPayload::json_object("chat_completions", body.as_object().unwrap().clone())
                .unwrap(),
        ));
        let stream = fixture
            .provider
            .clone()
            .execute(
                ProviderRequest::new(operation, request(false).candidate().clone()),
                context(frozen_profile(), CancellationToken::new()),
            )
            .await
            .unwrap();
        stream.try_collect::<Vec<_>>().await.unwrap();
        released(&fixture).await;
    }
    for request in upstream.received_requests().await.unwrap() {
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
        assert!(body["generationConfig"].get("maxOutputTokens").is_none());
        assert!(body["generationConfig"].get("thinkingConfig").is_none());
    }
}

#[tokio::test]
async fn unsupported_chat_search_options_fail_before_sending_and_release_the_lease() {
    use gateway_core::{
        engine::provider::ProviderRequest,
        operation::{GenerateRequest, Operation, ProtocolPayload},
        routing::{PublicModelId, RoutingContext},
    };
    let upstream = MockServer::start().await;
    let fixture = Fixture::new(&upstream.uri());
    let snapshot = search_snapshot(&fixture).await;
    for options in [
        json!({"user_location":{"type":"approximate","approximate":{"country":"US"}}}),
        json!({"search_context_size":"high"}),
    ] {
        let body = json!({"model":"fixture-model","messages":[{"role":"user","content":"hello"}],"web_search_options":options});
        let operation = Operation::Generate(GenerateRequest::from_protocol_payload(
            ProtocolPayload::json_object("chat_completions", body.as_object().unwrap().clone())
                .unwrap(),
        ));
        let plan = snapshot
            .plan(
                &PublicModelId::new("fixture-model").unwrap(),
                &operation,
                fixture.store.account_scope(),
                &RoutingContext::default(),
            )
            .unwrap();
        let error = fixture
            .provider
            .clone()
            .execute(
                ProviderRequest::new(operation, plan.candidates()[0].clone()),
                context(frozen_profile(), CancellationToken::new()),
            )
            .await
            .err()
            .expect("unsupported search options cannot silently disappear");
        assert_eq!(error.kind(), ProviderErrorKind::InvalidRequest);
        assert_eq!(error.send_state(), UpstreamSendState::NotSent);
        assert!(error.error_details().is_some());
        let public = gateway_core::error::GatewayError::from_provider(&error);
        assert_eq!(public.client_error_code(), Some("unsupported_parameter"));
        let field = options.as_object().unwrap().keys().next().unwrap();
        assert_eq!(
            public.client_error_parameter(),
            Some(format!("web_search_options.{field}").as_str())
        );
        released(&fixture).await;
    }
    assert!(upstream.received_requests().await.unwrap().is_empty());
}

async fn search_snapshot(fixture: &Fixture) -> gateway_core::routing::RuntimeSnapshot {
    use gateway_core::{
        routing::{ConfigRevision, ProviderModel, RuntimeSnapshot},
        settings::SettingsValues,
    };
    {
        let mut catalog = fixture.store.primary().catalog.lock().unwrap();
        let (_, bytes) = catalog.as_mut().unwrap();
        let mut value: serde_json::Value = serde_json::from_slice(bytes).unwrap();
        for level in ["low", "high"] {
            value["models"][format!("family-{level}")] = json!({"displayName": level,"modelId":"family","generationConfig":{"thinkingConfig":{"thinkingLevel":level.to_ascii_uppercase()}}});
        }
        value["models"]["search-only"] = json!({"displayName":"Search"});
        value["agySurfaceConfig"] =
            json!({"webSearchExperiences":{"experienceNames":["search-only","not-selected"]}});
        *bytes = value.to_string().into();
    }
    let kind = ProviderKind::new("antigravity").unwrap();
    let models = fixture.provider.query_model_capabilities().await.unwrap();
    assert!(
        models
            .iter()
            .any(|m| m.upstream_model().as_str() == "search-only")
    );
    RuntimeSnapshot::new(
        ConfigRevision::new(1).unwrap(),
        SettingsValues::new(1, "smart", Default::default(), None, None),
        vec![kind.clone()],
        models
            .iter()
            .map(|m| {
                ProviderModel::new(
                    kind.clone(),
                    m.upstream_model().clone(),
                    m.capabilities().clone(),
                )
            })
            .collect(),
        vec![],
    )
    .unwrap()
}

#[tokio::test]
async fn native_search_routes_the_client_helper_and_groups_and_preserves_grounding() {
    use gateway_core::{
        engine::provider::ProviderRequest,
        operation::{GenerateRequest, Operation, ProtocolPayload},
        routing::{PublicModelId, RoutingContext},
        validation::RoutingError,
    };
    let server = MockServer::start().await;
    let fixture = Fixture::new(&server.uri());
    let snapshot = search_snapshot(&fixture).await;
    let body = json!({
        "contents":[{"role":"user","parts":[{"text":"Find the source"}]}],
        "tools":[{"googleSearch":{"enhancedContent":{"imageSearch":{"maxResultCount":5}}}}],
        "generationConfig":{"candidateCount":1}
    });
    let operation = |body: &serde_json::Value, stream| {
        Operation::Generate(
            GenerateRequest::from_protocol_payload(
                ProtocolPayload::json_object("genai", body.as_object().unwrap().clone())
                    .unwrap()
                    .with_context(json!({"stream":stream}).as_object().unwrap().clone()),
            )
            .requiring_native_protocol(),
        )
    };
    let plan = |model: &str, op: &Operation| {
        snapshot.plan(
            &PublicModelId::new(model).unwrap(),
            op,
            fixture.store.account_scope(),
            &RoutingContext::default(),
        )
    };
    let grounded = json!({"candidates":[{"content":{"parts":[{"text":"Found"}]},"finishReason":"STOP",
        "groundingMetadata":{"groundingChunks":[{"web":{"uri":"https://example.org/source"}}]}}]});
    let cli_body = json!({
        "contents": body["contents"],
        "systemInstruction":{"parts":[{"text":"Search the web"}]},
        "generationConfig":{}, "tools":[{"googleSearch":{}}]
    });
    for (requested, target, _kind, body) in [
        (
            "gemini-3.1-flash-lite-preview",
            "search-only",
            "web_search",
            &cli_body,
        ),
        ("family", "search-only", "web_search", &body),
        ("family-low", "family-low", "agent", &body),
    ] {
        let op = operation(body, false);
        let route = plan(requested, &op).unwrap();
        let [candidate] = route.candidates() else {
            panic!("one eligible target")
        };
        let _upstream = Mock::given(path("/v1alpha:generateContent"))
            .and(body_partial_json(
                json!({"aicode":{"experience":target},
                    "contents":body["contents"],"tools":body["tools"],"generationConfig":body["generationConfig"]
                }),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!(grounded)))
            .expect(1)
            .mount_as_scoped(&server)
            .await;
        let events = fixture
            .provider
            .clone()
            .execute(
                ProviderRequest::new(op, candidate.clone()),
                context(frozen_profile(), CancellationToken::new()),
            )
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        let wire = events
            .iter()
            .find_map(|event| event.wire_event()?.raw_json_body())
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(wire).unwrap(),
            grounded
        );
        released(&fixture).await;
    }
    let mut mixed = body.clone();
    mixed["tools"]
        .as_array_mut()
        .unwrap()
        .push(json!({"functionDeclarations":[{"name":"lookup"}]}));
    let mut explicit = body.clone();
    explicit["generationConfig"]["thinkingConfig"] = json!({"thinkingLevel":"UNSUPPORTED"});
    for op in [
        operation(&body, true),
        operation(&json!({"contents":body["contents"]}), false),
        operation(&mixed, false),
        operation(&explicit, false),
    ] {
        assert!(matches!(
            plan("gemini-3.1-flash-lite-preview", &op),
            Err(RoutingError::ModelNotFound { .. })
        ));
        assert!(matches!(
            plan("family", &op),
            Err(RoutingError::InvalidReasoningVariant)
        ));
    }
    let helper = PublicModelId::new("gemini-3.1-flash-lite-preview").unwrap();
    let op = operation(&body, false);
    for target in ["family-low", "missing-mapped-model"] {
        let settings = snapshot
            .settings()
            .clone()
            .with_model_mappings([(helper.as_str().to_owned(), target.to_owned())].into());
        let result = snapshot.with_settings(&settings).unwrap().plan(
            &helper,
            &op,
            fixture.store.account_scope(),
            &RoutingContext::default(),
        );
        if target == "family-low" {
            let route = result.unwrap();
            assert_eq!(
                route.candidates()[0].upstream_model().unwrap().as_str(),
                target
            );
            assert!(!route.candidates()[0].uses_dedicated_web_search());
        } else {
            assert!(matches!(result, Err(RoutingError::ModelNotFound { .. })));
        }
    }
    server.verify().await;
}

#[tokio::test]
async fn chat_search_uses_catalog_target_and_delivers_grounded_terminal() {
    use gateway_core::{
        engine::provider::ProviderRequest,
        event::GatewayEvent,
        operation::{GenerateRequest, Operation, ProtocolPayload},
        routing::{PublicModelId, RoutingContext},
    };
    let server = MockServer::start().await;
    let fixture = Fixture::new(&server.uri());
    let snapshot = search_snapshot(&fixture).await;
    let body = json!({"model":"fixture-model","stream":true,"stream_options":{"include_usage":true},"messages":[{"role":"user","content":"你好"}],"web_search_options":{}});
    let op = Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object("chat_completions", body.as_object().unwrap().clone())
            .unwrap(),
    ));
    let plan = snapshot
        .plan(
            &PublicModelId::new("fixture-model").unwrap(),
            &op,
            fixture.store.account_scope(),
            &RoutingContext::default(),
        )
        .unwrap();
    let candidate = &plan.candidates()[0];
    assert_eq!(candidate.upstream_model().unwrap().as_str(), "search-only");
    Mock::given(path("/v1alpha:generateContent")).and(body_partial_json(json!({"aicode":{"experience":"search-only"},"tools":[{"googleSearch":{}}],"contents":[{"role":"user","parts":[{"text":"你好"}]}]}))).respond_with(ResponseTemplate::new(200).set_body_json(json!({
        "responseId":"r","candidates":[{"content":{"parts":[{"text":"前 "},{"text":"答案"}]},"finishReason":"STOP",
        "groundingMetadata":{"webSearchQueries":["你好"],"groundingChunks":[{"web":{"uri":"https://example.org","title":"来源"}}],
        "groundingSupports":[{"segment":{"partIndex":1,"endIndex":6},"groundingChunkIndices":[0]}]}}],"usageMetadata":{"promptTokenCount":5,"candidatesTokenCount":2}}))).expect(1).mount(&server).await;
    let mut stream = fixture
        .provider
        .clone()
        .execute(
            ProviderRequest::new(op, candidate.clone()),
            context(frozen_profile(), CancellationToken::new()),
        )
        .await
        .unwrap();
    let mut wire = Vec::new();
    while let Some(event) = stream.next().await {
        let event = event.unwrap();
        let terminal = event
            .canonical_facts()
            .iter()
            .any(|f| matches!(f, GatewayEvent::Completed(_)));
        for translated in stream.translate_native_response(event, terminal).unwrap() {
            if let Some(frame) = translated.wire_event() {
                assert_eq!(frame.protocol(), "chat_completions");
                wire.push(frame.data().clone());
            }
        }
    }
    let mut accumulator = gateway_protocol::chat_completions::ChatAccumulator::default();
    for chunk in &wire {
        accumulator.push(chunk).unwrap();
    }
    let response = accumulator.finish().unwrap();
    assert_eq!(response["model"], "fixture-model");
    assert_eq!(response["usage"]["total_tokens"], 7);
    let citation = &response["choices"][0]["message"]["annotations"][0]["url_citation"];
    assert_eq!(citation["start_index"], 2);
    assert_eq!(citation["end_index"], 4);
    assert_eq!(citation["url"], "https://example.org");
    server.verify().await;
    drop(stream);
    released(&fixture).await;
}
