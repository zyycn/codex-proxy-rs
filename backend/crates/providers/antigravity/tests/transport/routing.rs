//! 从项目发现、持久目录和额度刷新到实际推理的通道隔离

use crate::{
    credential::catalog::CatalogQuery,
    profile::Selection,
    support::{Fixture, context, model_request},
};
use futures::TryStreamExt;
use gateway_core::{
    engine::provider::{Provider, ProviderRequest},
    lifecycle::CancellationToken,
    operation::{Operation, RawJsonPayload, TokenCountRequest},
};
use serde_json::{Value, json};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{body_partial_json, header, method, path},
};

const NEON: &str = "gemini-4-neon-low";

async fn project(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/v1internal:loadCodeAssist"))
        .and(header("authorization", "Bearer fixture-access"))
        .and(header("x-aicode-account-track", "consumer"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "cloudaicompanionProject":"owned","currentTier":{"id":"basic"},
            "paidTier":{"id":"cloud-tier","description":"Cloud Pro"}
        })))
        .mount(server)
        .await;
    Mock::given(path("/v1internal:fetchAvailableModels"))
        .and(header("x-aicode-account-track", "consumer"))
        .and(body_partial_json(json!({"project":"owned"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "models":{(NEON):{"displayName":"Neon (Low)","maxOutputTokens":8192,"quotaInfo":{"remainingFraction":0.75},"future":"kept"}},
            "agentModelSorts":[{"groups":[{"modelIds":[NEON]}]}],
            "groupedModels":{"gemini-4-neon":{"supportedThinkingLevels":[{"thinkingSuffix":"LOW"}]}},
            "webSearchModelIds":[NEON]
        }))).mount(server).await;
}

async fn flags(server: &MockServer, prediction: bool, licenses: bool) {
    Mock::given(method("GET"))
        .and(path("/v1alpha:fetchConfig"))
        .and(header("x-aicode-account-track", "consumer"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "experimentConfig":{"experimentFlags":[
                {"name":"use-aicode-mendel","boolValue":true},
                {"name":"enable-inference-traffic-migration","boolValue":prediction},
                {"name":"use-aicode-fetch-licenses","boolValue":licenses},
                {"name":"shadow-call-aicode-models","boolValue":true},
                {"name":"dark-launch-aicode-quota-status","boolValue":true}
            ]},
            "availableExperiences":[{"name":"shadow-only","model":{"displayName":"Hidden"}}]
        })))
        .mount(server)
        .await;
}

async fn license(server: &MockServer) {
    Mock::given(path("/v1alpha:fetchLicenses"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"licenses":[{"userTier":"migrated-tier"}]})),
        )
        .expect(1)
        .mount(server)
        .await;
}

async fn refresh(f: &Fixture) {
    let id = f
        .store
        .primary()
        .loaded
        .lock()
        .unwrap()
        .account
        .id()
        .clone();
    let result = f
        .catalog
        .account_models(&id, CatalogQuery::Refresh)
        .await
        .unwrap();
    assert_eq!(result.models.len(), 1);
    assert_eq!(result.models[0].id.as_str(), NEON);
}

fn ctx() -> gateway_core::engine::AttemptContext {
    context(
        Selection::default().resolve("2.43.0", None).frozen(),
        CancellationToken::new(),
    )
}

async fn run(f: &Fixture, stream: bool) -> Result<(), gateway_core::error::ProviderError> {
    let events = f
        .provider
        .clone()
        .execute(model_request(stream, NEON), ctx())
        .await?
        .try_collect::<Vec<_>>()
        .await?;
    let wire = events.iter().find_map(|e| e.wire_event()).unwrap();
    let body: Value = if stream {
        wire.data().clone()
    } else {
        serde_json::from_slice(wire.raw_json_body().unwrap()).unwrap()
    };
    assert_eq!(body["opaque"], "preserved");
    assert!(body.get("project").is_none());
    Ok(())
}

fn generated(stream: bool, cloud: bool) -> ResponseTemplate {
    let body = json!({"candidates":[{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}],"opaque":"preserved"});
    let body = if cloud {
        json!({"project":"internal","response":body})
    } else {
        body
    };
    if stream {
        ResponseTemplate::new(200).set_body_raw(format!("data: {body}\n\n"), "text/event-stream")
    } else {
        ResponseTemplate::new(200).set_body_json(body)
    }
}

#[tokio::test]
async fn project_catalog_and_quota_survive_independent_license_and_generation_migration() {
    for (prediction, licenses) in [(false, false), (false, true), (true, false)] {
        let server = MockServer::start().await;
        project(&server).await;
        flags(&server, prediction, licenses).await;
        Mock::given(path("/v1alpha:fetchLicenses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"licenses":[{"userTier":"ai-tier","tierDisplayName":"AI Pro"}]}),
            ))
            .expect(u64::from(prediction || licenses))
            .mount(&server)
            .await;
        Mock::given(path("/v1internal:retrieveUserQuotaSummary"))
            .and(header("x-aicode-account-track", "consumer"))
            .and(body_partial_json(json!({"project":"owned"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"groups":[
                {"displayName":"Gemini","description":"Models within this group: Neon","buckets":[
                    {"bucketId":"neon-5h","displayName":"Short","window":"5h","remainingFraction":0.75}
                ]}
            ]}))).expect(1).mount(&server).await;
        let f = Fixture::new(&server.uri());
        let id = f
            .store
            .primary()
            .loaded
            .lock()
            .unwrap()
            .account
            .id()
            .clone();
        f.quota.refresh(&id).await.unwrap();
        let quota = f.quota.read(&id).await.unwrap();
        assert_eq!(
            quota.plan_type.as_deref(),
            Some(if prediction || licenses {
                "ai-tier"
            } else {
                "cloud-tier"
            })
        );
        assert_eq!(quota.windows[0].used_percent, Some(25.0));
        assert_eq!(
            quota.windows[0].local_usage_attribution,
            gateway_admin::model::provider_credentials::QuotaLocalUsageAttribution::Models(
                gateway_admin::model::provider_credentials::QuotaModelGroup {
                    ids: [NEON.to_owned()].into(),
                    denied_until: None,
                    usage_since: None,
                }
            )
        );
        let catalogs = f.catalog.catalogs().await.unwrap();
        let catalog = &catalogs[0].1;
        assert_eq!(catalog.models.len(), 1);
        assert_eq!(catalog.models[NEON].max_output_tokens(), Some(8192));
        assert_eq!(catalog.web_search_model(), Some(NEON));
        assert_eq!(catalog.discovery_order().unwrap()[NEON], 0);
        assert!(!catalog.models[NEON].0.contains_key("quotaInfo"));
        assert_eq!(catalog.models[NEON].0["future"], "kept");
        let before = server.received_requests().await.unwrap().len();
        assert_eq!(before, 4 + usize::from(prediction || licenses));
        for stream in [false, true] {
            let action = if stream {
                "streamGenerateContent"
            } else {
                "generateContent"
            };
            let version = if prediction { "v1alpha" } else { "v1internal" };
            Mock::given(path(format!("/{version}:{action}")))
                .and(header("x-aicode-account-track", "consumer"))
                .respond_with(generated(stream, !prediction))
                .expect(1)
                .mount(&server)
                .await;
            run(&f, stream).await.unwrap();
            let requests = server.received_requests().await.unwrap();
            let last = requests.last().unwrap();
            assert_eq!(last.url.query(), stream.then_some("alt=sse"));
            assert_eq!(last.headers["x-aicode-account-track"], "consumer");
            let body: Value = last.body_json().unwrap();
            if prediction {
                assert_eq!(body["aicode"]["experience"], NEON);
                assert_eq!(body["entitlement"]["userTier"], "ai-tier");
                assert!(body.get("project").is_none());
            } else {
                assert_eq!(body["project"], "owned");
                assert_eq!(body["model"], NEON);
                assert_eq!(body["request"]["contents"][0]["parts"][0]["text"], "hello");
                assert!(body.get("aicode").is_none());
            }
        }
        assert_eq!(server.received_requests().await.unwrap().len(), before + 2);
    }
}

#[tokio::test]
async fn config_fallback_and_migration_change_are_applied_on_catalog_refresh() {
    let server = MockServer::start().await;
    project(&server).await;
    license(&server).await;
    let f = Fixture::new(&server.uri());
    let unavailable = Mock::given(path("/v1alpha:fetchConfig"))
        .respond_with(ResponseTemplate::new(503))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    Mock::given(path("/v1internal:listExperiments"))
        .and(header("x-aicode-account-track", "consumer"))
        .and(body_partial_json(json!({"project":"owned"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"flags":[
            {"name":"enable-inference-traffic-migration","boolValue":true}
        ]})))
        .expect(1)
        .mount(&server)
        .await;
    refresh(&f).await;
    Mock::given(path("/v1alpha:generateContent"))
        .and(body_partial_json(
            json!({"entitlement":{"userTier":"migrated-tier"}}),
        ))
        .respond_with(generated(false, false))
        .expect(1)
        .mount(&server)
        .await;
    run(&f, false).await.unwrap();
    drop(unavailable);
    flags(&server, false, false).await;
    refresh(&f).await;
    Mock::given(path("/v1internal:generateContent"))
        .respond_with(generated(false, true))
        .expect(1)
        .mount(&server)
        .await;
    run(&f, false).await.unwrap();
    Mock::given(path("/v1internal:countTokens"))
        .and(header("x-aicode-account-track", "consumer"))
        .and(body_partial_json(
            json!({"request":{"contents":[{"parts":[{"text":"ok"}]}]}}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"totalTokens":12})))
        .expect(1)
        .mount(&server)
        .await;
    let count = Operation::CountTokens(TokenCountRequest::from_raw_json(
        RawJsonPayload::new(
            "genai",
            br#"{"contents":[{"parts":[{"text":"ok"}]}]}"#.to_vec().into(),
        )
        .unwrap(),
    ));
    let events = f
        .provider
        .clone()
        .execute(
            ProviderRequest::new(count, model_request(false, NEON).candidate().clone()),
            ctx(),
        )
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    let raw = events[0].wire_event().unwrap().raw_json_body().unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(raw).unwrap()["totalTokens"],
        12
    );
}

#[tokio::test]
async fn only_a_confirmed_scope_rejection_before_delivery_can_switch_generation() {
    for stream in [false, true] {
        let server = MockServer::start().await;
        project(&server).await;
        flags(&server, true, false).await;
        license(&server).await;
        let f = Fixture::new(&server.uri());
        refresh(&f).await;
        let action = if stream {
            "streamGenerateContent"
        } else {
            "generateContent"
        };
        let endpoint = format!("/v1alpha:{action}");
        let missing = Mock::given(path(endpoint.clone()))
            .respond_with(
                ResponseTemplate::new(404).set_body_json(json!({"error":{"status":"NOT_FOUND"}})),
            )
            .expect(1)
            .mount_as_scoped(&server)
            .await;
        let before = server.received_requests().await.unwrap().len();
        assert_eq!(
            run(&f, stream).await.unwrap_err().upstream_status(),
            Some(404)
        );
        assert_eq!(server.received_requests().await.unwrap().len(), before + 1);
        drop(missing);
        Mock::given(path(endpoint))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({"error":{"status":"PERMISSION_DENIED","details":[
                {"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"ACCESS_TOKEN_SCOPE_INSUFFICIENT"}
            ]}}))).expect(1).mount(&server).await;
        Mock::given(path(format!("/v1internal:{action}")))
            .respond_with(generated(stream, true))
            .expect(2)
            .mount(&server)
            .await;
        run(&f, stream).await.unwrap();
        run(&f, stream).await.unwrap();
        assert_eq!(server.received_requests().await.unwrap().len(), before + 4);
    }
}

#[tokio::test]
async fn scope_fallback_rechecks_account_egress_before_contacting_cloud_code() {
    let server = MockServer::start().await;
    project(&server).await;
    flags(&server, true, false).await;
    license(&server).await;
    let fixture = Fixture::new(&server.uri());
    refresh(&fixture).await;
    let blocked = fixture.store.blocked_account.clone();
    Mock::given(path("/v1alpha:generateContent"))
        .respond_with(move |_: &wiremock::Request| {
            *blocked.lock().unwrap() = Some(gateway_core::account::ProviderAccountId::new("acct_fixture").unwrap());
            ResponseTemplate::new(403).set_body_json(json!({"error":{"status":"PERMISSION_DENIED","details":[
                {"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"ACCESS_TOKEN_SCOPE_INSUFFICIENT"}
            ]}}))
        })
        .expect(1)
        .mount(&server)
        .await;
    let before = server.received_requests().await.unwrap().len();
    let failure = run(&fixture, false).await.unwrap_err();
    assert_eq!(
        failure.kind(),
        gateway_core::error::ProviderErrorKind::NoEligibleAccount
    );
    assert_eq!(server.received_requests().await.unwrap().len(), before + 1);
}

#[tokio::test]
async fn malformed_project_never_publishes_an_unscoped_catalog() {
    let server = MockServer::start().await;
    Mock::given(path("/v1internal:loadCodeAssist"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"cloudaicompanionProject":"  "})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let f = Fixture::new(&server.uri());
    let id = f
        .store
        .primary()
        .loaded
        .lock()
        .unwrap()
        .account
        .id()
        .clone();
    assert!(
        f.catalog
            .account_models(&id, CatalogQuery::Refresh)
            .await
            .is_err()
    );
    let saved = f
        .catalog
        .account_models(&id, CatalogQuery::Read)
        .await
        .unwrap();
    assert_eq!(saved.models[0].id.as_str(), "fixture-model");
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn late_scope_error_is_delivered_once_without_replaying_the_stream() {
    let server = MockServer::start().await;
    project(&server).await;
    flags(&server, true, false).await;
    license(&server).await;
    let f = Fixture::new(&server.uri());
    refresh(&f).await;
    let before = server.received_requests().await.unwrap().len();
    let start = json!({"candidates":[{"content":{"parts":[{"text":"partial"}]}}]});
    let denied = json!({"error":{"code":403,"status":"PERMISSION_DENIED","details":[
        {"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"ACCESS_TOKEN_SCOPE_INSUFFICIENT"}
    ]}});
    Mock::given(path("/v1alpha:streamGenerateContent"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            format!("data: {start}\n\ndata: {denied}\n\n"),
            "text/event-stream",
        ))
        .expect(1)
        .mount(&server)
        .await;
    let mut events = f
        .provider
        .clone()
        .execute(model_request(true, NEON), ctx())
        .await
        .unwrap();
    let first = events.try_next().await.unwrap().unwrap();
    assert_eq!(
        first.wire_event().unwrap().data()["candidates"][0]["content"]["parts"][0]["text"],
        "partial"
    );
    let mut error = events.try_next().await.unwrap_err();
    assert_eq!(error.upstream_status(), Some(403));
    // 交付屏障由 Core 管理，Provider 不可声明安全重放，也不可要求换号
    assert!(!error.replay_is_safe());
    assert!(error.pre_delivery_retry().is_none());
    let denied = error.take_atomic_client_events();
    assert_eq!(denied.len(), 1);
    assert_eq!(
        denied[0].wire_event().unwrap().data()["error"]["details"][0]["reason"],
        "ACCESS_TOKEN_SCOPE_INSUFFICIENT"
    );
    assert!(events.try_next().await.unwrap().is_none());
    assert_eq!(server.received_requests().await.unwrap().len(), before + 1);
}

#[tokio::test]
async fn project_catalog_rate_limit_delays_quota_refresh_without_losing_previous_models() {
    let server = MockServer::start().await;
    project(&server).await;
    flags(&server, false, false).await;
    Mock::given(path("/v1internal:retrieveUserQuotaSummary"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"groups":[]})))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/v1internal:fetchAvailableModels"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "1200"))
        .with_priority(1)
        .expect(1)
        .mount(&server)
        .await;
    let f = Fixture::new(&server.uri());
    let id = gateway_core::account::ProviderAccountId::new("acct_fixture").unwrap();
    assert!(f.quota.refresh(&id).await.is_err());
    tokio::time::pause();
    tokio::time::advance(std::time::Duration::from_secs(1199)).await;
    tokio::time::resume();
    assert!(f.quota.refresh(&id).await.is_err());
    assert!(f.store.primary().quota.lock().unwrap().is_none());
    let saved = f
        .catalog
        .account_models(&id, CatalogQuery::Read)
        .await
        .unwrap();
    assert_eq!(saved.models[0].id.as_str(), "fixture-model");
    assert_eq!(server.received_requests().await.unwrap().len(), 4);
}

#[tokio::test]
async fn same_model_uses_the_selected_accounts_own_project_or_license() {
    use crate::support::{account_scope, context_with_scope};
    use gateway_core::account::{AccountSelectionPolicy, ProviderAccountId, RotationStrategy};
    let server = MockServer::start().await;
    let f = Fixture::with_two_accounts(&server.uri());
    project(&server).await;
    flags(&server, false, false).await;
    refresh(&f).await;
    server.reset().await;
    crate::support::projectless(&server).await;
    Mock::given(path("/v1alpha:fetchConfig"))
        .and(header("authorization", "Bearer standby-access"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "availableExperiences":[{"name":NEON,"model":{"displayName":"Neon"}}]
        })))
        .expect(1)
        .mount(&server)
        .await;
    let standby = ProviderAccountId::new("acct_standby").unwrap();
    f.catalog
        .account_models(&standby, CatalogQuery::Refresh)
        .await
        .unwrap();
    Mock::given(path("/v1alpha:generateContent"))
        .and(header("authorization", "Bearer standby-access"))
        .and(body_partial_json(
            json!({"entitlement":{"userTier":"standby-tier"},"aicode":{"experience":NEON}}),
        ))
        .respond_with(generated(false, false))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/v1internal:generateContent"))
        .and(header("authorization", "Bearer fixture-access"))
        .and(body_partial_json(json!({"project":"owned","model":NEON})))
        .respond_with(generated(false, true))
        .expect(1)
        .mount(&server)
        .await;
    let scoped = context_with_scope(
        gateway_core::engine::RequestAttemptContext::new(
            gateway_core::engine::ModelRequestId::new("req_standby").unwrap(),
            gateway_core::policy::ClientApiKeyId::new("key_standby").unwrap(),
        )
        .with_request_profile(Some(Selection::default().resolve("2.43.0", None).frozen())),
        AccountSelectionPolicy::new(RotationStrategy::Smart, std::num::NonZeroU32::MIN),
        CancellationToken::new(),
        account_scope([standby]),
    );
    f.provider
        .clone()
        .execute(model_request(false, NEON), scoped)
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    run(&f, false).await.unwrap();
    assert_eq!(server.received_requests().await.unwrap().len(), 4);
}
