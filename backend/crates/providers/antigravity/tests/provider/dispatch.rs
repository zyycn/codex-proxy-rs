//! 验证预热的目标账号、模型组准入、付费隔离与生成终态

use crate::support::{Fixture, aicode_config, projectless};
use gateway_core::{
    account::ProviderAccount,
    error::ProviderErrorKind,
    provider_ports::{ProviderCooldownScope, ProviderScopedCooldown},
    routing::UpstreamModelId,
    upstream::UpstreamSendState,
};
use serde_json::json;
use std::time::{Duration, SystemTime};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{body_partial_json, header, path},
};

const MODEL: &str = "fixture-model";
const GROUP: &str = "gemini-5h";
const PROMPT: &str = "周五之后是星期几？";
const GENERATE: &str = "/v1alpha:generateContent";

async fn ready(server: &MockServer) -> (Fixture, ProviderAccount) {
    projectless(server).await;
    let catalog = aicode_config(json!({"models":{
        (MODEL):{"displayName":"Gemini", "modelProvider":"GOOGLE"}
    }}));
    let quota = json!({"quotaSummary":{"groups":[{
        "displayName":"Gemini Models",
        "buckets":[{"bucketId":GROUP,"displayName":"5h","refreshWindowLabel":"5h",
            "remainingFraction":1.0,"resetTime":"2099-01-01T00:00:00Z"}]
    }]}});
    for (endpoint, body) in [
        (
            "/v1alpha:fetchLicenses",
            json!({"licenses":[{"userTier":"g1-pro-tier","tierDisplayName":"Google AI Pro"}]}),
        ),
        ("/v1alpha:fetchConfig", catalog),
        ("/v1alpha:fetchQuotaStatus", quota),
    ] {
        Mock::given(path(endpoint))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }
    let fixture = Fixture::with_two_accounts(&server.uri());
    let primary = fixture.store.primary();
    let id = primary.loaded.lock().unwrap().account.id().clone();
    fixture.quota.refresh(&id).await.unwrap();
    let account = {
        let mut loaded = primary.loaded.lock().unwrap();
        loaded.account = loaded.account.clone().with_auto_use_quota_credits(true);
        loaded.account.clone()
    };
    (fixture, account)
}

async fn released(fixture: &Fixture) {
    tokio::time::timeout(Duration::from_secs(1), async {
        while fixture.store.active_leases() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn warmup_uses_the_pinned_oauth_account_without_enabling_credits() {
    let server = MockServer::start().await;
    let (fixture, account) = ready(&server).await;
    Mock::given(path(GENERATE))
        .and(header("authorization", "Bearer fixture-access"))
        .and(body_partial_json(json!({
            "aicode":{"experience":MODEL},
            "contents":[{"role":"user","parts":[{"text":PROMPT}]}]
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "candidates":[{"content":{"parts":[{"text":"周六"}]},"finishReason":"STOP"}]
        })))
        .expect(1)
        .mount(&server)
        .await;
    assert!(
        fixture
            .provider
            .clone()
            .dispatch_warmup(&account, MODEL, PROMPT, GROUP)
            .await
            .unwrap()
    );
    let requests = server.received_requests().await.unwrap();
    let sent = requests.iter().find(|r| r.url.path() == GENERATE).unwrap();
    assert!(
        sent.body_json::<serde_json::Value>().unwrap()["aicode"]
            .get("enabledCredits")
            .is_none()
    );
    assert!(
        fixture
            .store
            .primary()
            .loaded
            .lock()
            .unwrap()
            .account
            .auto_use_quota_credits()
    );
    assert_eq!(
        fixture.store.lease_attempts.lock().unwrap().as_slice(),
        std::slice::from_ref(account.id())
    );
    released(&fixture).await;
}

#[tokio::test]
async fn warmup_skips_changed_groups_cooldowns_missing_observations_and_api_keys() {
    let server = MockServer::start().await;
    let (fixture, account) = ready(&server).await;
    let dispatch = |account, group| {
        fixture
            .provider
            .clone()
            .dispatch_warmup(account, MODEL, PROMPT, group)
    };
    assert!(!dispatch(&account, "3p-5h").await.unwrap());
    fixture
        .store
        .cooldowns
        .lock()
        .unwrap()
        .push(ProviderScopedCooldown::new(
            account.id().clone(),
            account.revision(),
            ProviderCooldownScope::upstream_model(UpstreamModelId::new(MODEL).unwrap()),
            SystemTime::now() + Duration::from_secs(60),
        ));
    assert!(!dispatch(&account, GROUP).await.unwrap());
    fixture.store.cooldowns.lock().unwrap().clear();
    *fixture.store.primary().quota.lock().unwrap() = None;
    assert!(!dispatch(&account, GROUP).await.unwrap());
    fixture.store.use_api_key(&server.uri());
    let direct = fixture
        .store
        .primary()
        .loaded
        .lock()
        .unwrap()
        .account
        .clone();
    assert!(!dispatch(&direct, GROUP).await.unwrap());
    assert!(fixture.store.lease_attempts.lock().unwrap().is_empty());
    assert!(
        !server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .any(|r| r.url.path() == GENERATE)
    );
}

#[tokio::test]
async fn warmup_does_not_accept_a_blocked_generation_as_completed() {
    let server = MockServer::start().await;
    let (fixture, account) = ready(&server).await;
    Mock::given(path(GENERATE))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "promptFeedback":{"blockReason":"SAFETY"}
        })))
        .expect(1)
        .mount(&server)
        .await;
    let err = fixture
        .provider
        .clone()
        .dispatch_warmup(&account, MODEL, PROMPT, GROUP)
        .await
        .unwrap_err();
    assert_eq!(err.kind(), ProviderErrorKind::Protocol);
    assert_eq!(err.send_state(), UpstreamSendState::Sent);
    released(&fixture).await;
}

#[tokio::test]
async fn saturated_warmup_does_not_switch_accounts_and_cancellation_releases_the_lease() {
    let server = MockServer::start().await;
    let (fixture, account) = ready(&server).await;
    Mock::given(path(GENERATE))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(60)))
        .expect(1)
        .mount(&server)
        .await;
    let dispatch = || {
        fixture
            .provider
            .clone()
            .dispatch_warmup(&account, MODEL, PROMPT, GROUP)
    };
    let mut pending = Box::pin(dispatch());
    tokio::time::timeout(Duration::from_secs(2), async {
        tokio::select! {
            _ = &mut pending => panic!("预热在上游响应前结束"),
            _ = async {
                while !server.received_requests().await.unwrap().iter().any(|r| r.url.path()==GENERATE) {
                    tokio::task::yield_now().await;
                }
            } => {}
        }
        assert_eq!(fixture.store.active_leases(), 1);
        assert!(!dispatch().await.unwrap());
    }).await.unwrap();
    drop(pending);
    released(&fixture).await;
}

#[tokio::test]
async fn warmup_worker_claims_platform_schedule_and_sends_configured_prompt_once() {
    use gateway_core::{
        lifecycle::CancellationToken,
        task::{WorkerContribution, WorkerCycleContext, WorkerRunnable},
    };
    let server = MockServer::start().await;
    let (fixture, _) = ready(&server).await;
    let text = "一米等于多少厘米？";
    *fixture.store.platform_settings.lock().unwrap() = Some(
        serde_json::from_value(json!({
            "backgroundRefresh":false, "warmupEnabled":true, "warmupCron":"* * * * *",
            "warmupModels":[MODEL], "warmupPrompts":[text]
        }))
        .unwrap(),
    );
    Mock::given(path(GENERATE))
        .and(body_partial_json(
            json!({"contents":[{"role":"user","parts":[{"text":text}]}]}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "candidates":[{"content":{"parts":[{"text":"100"}]},"finishReason":"STOP"}]
        })))
        .expect(1)
        .mount(&server)
        .await;
    let WorkerContribution::Registration(worker) =
        crate::provider::workers::warmup(fixture.provider.clone(), Default::default()).unwrap()
    else {
        panic!("缺少预热任务")
    };
    let WorkerRunnable::Scheduled { task, lease, .. } = worker.runnable else {
        panic!("应为周期任务")
    };
    assert!(lease.is_some());
    for _ in 0..2 {
        task.run_cycle(WorkerCycleContext::new(
            worker.id.clone(),
            None,
            CancellationToken::new(),
        ))
        .await
        .unwrap();
    }
    released(&fixture).await;
}
