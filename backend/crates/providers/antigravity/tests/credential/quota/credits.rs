//! 生成余额反馈的持久化、窗口新鲜度与迟到观测隔离

use crate::support::{Fixture, context, request};
use futures::TryStreamExt;
use gateway_core::{engine::provider::Provider, lifecycle::CancellationToken};
use serde_json::json;
use std::time::{Duration, SystemTime};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

async fn upstream(server: &MockServer) {
    Mock::given(path("/v1alpha:fetchLicenses"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"licenses":[{"userTier":"g1-pro-tier","tierDisplayName":"Google AI Pro"}]}),
        ))
        .mount(server)
        .await;
    Mock::given(path("/v1alpha:fetchConfig"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"availableExperiences":[{"name":"fixture-model","model":{"modelId":"fixture-model","displayName":"Fixture"}}]})))
        .mount(server).await;
    Mock::given(path("/v1alpha:fetchQuotaStatus"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "buckets":[{"model":{"modelId":"fixture-model"},"remainingFraction":0.8}],
            "quotaSummary":{"groups":[{"displayName":"Fixture","description":"Models within this group: Fixture","buckets":[{"bucketId":"fixture-5h","displayName":"Five hours","refreshWindowLabel":"5h","remainingFraction":0.8}]}]},
            "availableCredits":[{"creditType":"GOOGLE_ONE_AI","creditAmount":"100"}]
        }))).mount(server).await;
}

#[tokio::test]
async fn stream_delivers_credit_frames_before_one_terminal_balance_write() {
    use futures::StreamExt;
    use std::sync::atomic::Ordering;
    let server = MockServer::start().await;
    crate::support::projectless(&server).await;
    upstream(&server).await;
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
    let mut body = String::new();
    for balance in [90, 80, 70] {
        let frame = json!({"candidates":[{"content":{"parts":[{"text":"OK"}]},"finishReason":"STOP"}],
            "creditUsageMetadata":{"remainingCredits":[{"creditType":"GOOGLE_ONE_AI","creditAmount":balance.to_string()}]}});
        body.push_str(&format!("data: {frame}\n\n"));
    }
    Mock::given(path("/v1alpha:streamGenerateContent"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
        .expect(1)
        .mount(&server)
        .await;
    f.store.quota_writes.store(0, Ordering::SeqCst);
    let mut events = f
        .provider
        .clone()
        .execute(
            request(true),
            context(
                crate::profile::Selection::default()
                    .resolve("2.43.0", None)
                    .frozen(),
                CancellationToken::new(),
            ),
        )
        .await
        .unwrap();
    let mut frames = 0;
    while let Some(event) = events.next().await {
        if event.unwrap().wire_event().is_some() {
            frames += 1;
            assert_eq!(f.store.quota_writes.load(Ordering::SeqCst), 0);
        }
    }
    assert_eq!(frames, 3);
    assert_eq!(f.store.quota_writes.load(Ordering::SeqCst), 1);
    assert_eq!(
        f.quota
            .read(&id)
            .await
            .unwrap()
            .credits
            .unwrap()
            .balance
            .as_deref(),
        Some("70")
    );
}

#[tokio::test]
async fn json_and_trailing_sse_credit_balances_persist_without_refreshing_quota_windows() {
    for stream in [false, true] {
        let server = MockServer::start().await;
        crate::support::projectless(&server).await;
        upstream(&server).await;
        let f = Fixture::new(&server.uri());
        let account = f.store.primary().loaded.lock().unwrap().account.clone();
        f.quota.refresh(account.id()).await.unwrap();
        let before = f.quota.read(account.id()).await.unwrap();
        let content = json!({"candidates":[{"content":{"parts":[{"text":"OK"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":4,"candidatesTokenCount":2,"totalTokenCount":6}});
        for (metadata, balance) in [
            (
                json!({"remainingCredits":[{"creditType":"GOOGLE_ONE_AI","creditAmount":"73"}]}),
                "73",
            ),
            (
                json!({"consumedCredits":[{"creditType":"GOOGLE_ONE_AI","creditAmount":"9"}]}),
                "73",
            ),
            (
                json!({"remainingCredits":[{"creditType":"GOOGLE_ONE_AI","creditAmount":"invalid"}]}),
                "73",
            ),
            (
                json!({"remainingCredits":[{"creditType":"GOOGLE_ONE_AI"}]}),
                "0",
            ),
        ] {
            let final_frame = json!({"creditUsageMetadata":metadata,"futureField":{"precision":1234567890123456789_u64}});
            let mut json_response = content.clone();
            json_response
                .as_object_mut()
                .unwrap()
                .extend(final_frame.as_object().unwrap().clone());
            let template = if stream {
                ResponseTemplate::new(200).set_body_raw(
                    format!("data: {content}\n\ndata: {final_frame}\n\n"),
                    "text/event-stream",
                )
            } else {
                ResponseTemplate::new(200).set_body_json(&json_response)
            };
            let guard = Mock::given(path(if stream {
                "/v1alpha:streamGenerateContent"
            } else {
                "/v1alpha:generateContent"
            }))
            .respond_with(template)
            .expect(1)
            .mount_as_scoped(&server)
            .await;
            let events = f
                .provider
                .clone()
                .execute(
                    request(stream),
                    context(
                        crate::profile::Selection::default()
                            .resolve("2.43.0", None)
                            .frozen(),
                        CancellationToken::new(),
                    ),
                )
                .await
                .unwrap()
                .try_collect::<Vec<_>>()
                .await
                .unwrap();
            let frame = events
                .iter()
                .filter_map(|e| e.wire_event())
                .next_back()
                .unwrap();
            let delivered = if stream {
                frame.data().clone()
            } else {
                serde_json::from_slice(frame.raw_json_body().unwrap()).unwrap()
            };
            assert_eq!(delivered["creditUsageMetadata"], metadata);
            assert_eq!(delivered["futureField"], final_frame["futureField"]);
            let after = f.quota.read(account.id()).await.unwrap();
            assert_eq!(after.credits.unwrap().balance.as_deref(), Some(balance));
            assert_eq!(after.observed_at, before.observed_at);
            assert_eq!(
                after.windows[0].used_percent,
                before.windows[0].used_percent
            );
            assert_eq!(after.plan_type_display.as_deref(), Some("Google AI Pro"));
            drop(guard);
        }
    }
}

#[tokio::test]
async fn credit_feedback_cannot_postpone_window_refresh_or_replace_newer_credits() {
    let server = MockServer::start().await;
    crate::support::projectless(&server).await;
    upstream(&server).await;
    let f = Fixture::new(&server.uri());
    let primary = f.store.primary();
    let account = primary.loaded.lock().unwrap().account.clone();
    f.quota.refresh(account.id()).await.unwrap();
    let old = SystemTime::now() - Duration::from_secs(600);
    primary.quota.lock().unwrap().as_mut().unwrap().observed_at = old;
    let credit = |balance| {
        serde_json::from_value(json!({"creditType":"GOOGLE_ONE_AI","creditAmount":balance}))
            .unwrap()
    };
    let now = SystemTime::now();
    assert!(
        f.quota
            .record_credit(&account, &credit("40"), now)
            .await
            .unwrap()
    );
    assert!(
        !f.quota
            .record_credit(&account, &credit("80"), old)
            .await
            .unwrap()
    );
    assert_eq!(
        f.quota
            .read(account.id())
            .await
            .unwrap()
            .credits
            .unwrap()
            .balance
            .as_deref(),
        Some("40")
    );
    *primary.last_generation.lock().unwrap() = Some(now - Duration::from_secs(1));
    f.quota.reconcile(&CancellationToken::new()).await.unwrap();
    let refreshed = f.quota.read(account.id()).await.unwrap();
    assert!(SystemTime::from(refreshed.observed_at.unwrap()) > now);
    assert_eq!(refreshed.credits.unwrap().balance.as_deref(), Some("100"));
    assert!(
        !f.quota
            .record_credit(&account, &credit("10"), now)
            .await
            .unwrap()
    );
    // 迟到的生成不能写入重新授权后的账号
    primary.loaded.lock().unwrap().account = gateway_core::account::ProviderAccount::new(
        account.id().clone(),
        account.provider().clone(),
        account.name().into(),
        account.upstream_user_id().map(str::to_owned),
        account.authentication_kind().into(),
        gateway_core::account::CredentialRevision::new(account.revision().get() + 1).unwrap(),
        account.access_token_expires_at(),
    );
    assert!(
        f.quota
            .record_credit(&account, &credit("10"), SystemTime::now())
            .await
            .is_err()
    );
    let stored = primary.quota.lock().unwrap();
    let document = stored.as_ref().unwrap().quota.expose_to_provider();
    assert_eq!(
        document["tier"]["availableCredits"][0]["creditAmount"],
        "100"
    );
}

#[tokio::test]
async fn in_flight_full_refresh_keeps_later_credit_observation() {
    let server = MockServer::start().await;
    crate::support::projectless(&server).await;
    upstream(&server).await;
    let f = Fixture::new(&server.uri());
    let account = f.store.primary().loaded.lock().unwrap().account.clone();
    f.quota.refresh(account.id()).await.unwrap();
    let guard = Mock::given(path("/v1alpha:fetchQuotaStatus"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_millis(120)).set_body_json(json!({"quotaSummary":{"groups":[]},"availableCredits":[{"creditType":"GOOGLE_ONE_AI","creditAmount":"90"}]})))
        .with_priority(1).expect(1).mount_as_scoped(&server).await;
    let query = f.quota.refresh(account.id());
    let passive = async {
        loop {
            if server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter(|r| r.url.path() == "/v1alpha:fetchQuotaStatus")
                .count()
                >= 2
            {
                break;
            }
            tokio::task::yield_now().await;
        }
        let credit =
            serde_json::from_value(json!({"creditType":"GOOGLE_ONE_AI","creditAmount":"70"}))
                .unwrap();
        f.quota
            .record_credit(&account, &credit, SystemTime::now())
            .await
            .unwrap();
    };
    let (query, passive) =
        tokio::join!(query, tokio::time::timeout(Duration::from_secs(5), passive));
    passive.unwrap();
    query.unwrap();
    assert_eq!(
        f.quota
            .read(account.id())
            .await
            .unwrap()
            .credits
            .unwrap()
            .balance
            .as_deref(),
        Some("70")
    );
    drop(guard);
}
