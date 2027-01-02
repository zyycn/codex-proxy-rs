//! 真实分组额度投影、模型独立调度与迟到观测隔离

use crate::credential::catalog::CatalogQuery;
use crate::support::Fixture;
use gateway_admin::model::provider_credentials::{QuotaLocalUsageAttribution, QuotaModelGroup};
use gateway_core::{
    account::{CredentialRevision, CredentialState, ProviderAccount, QuotaState},
    lifecycle::CancellationToken,
};
use serde_json::json;
use std::time::{Duration, SystemTime};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

async fn upstream(server: &MockServer, remaining: serde_json::Value, delay: Duration) {
    Mock::given(path("/v1alpha:fetchLicenses"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"licenses":[{"userTier":"g1-pro-tier","tierDisplayName":"Google AI Pro"}]}),
        ))
        .mount(server)
        .await;
    Mock::given(path("/v1alpha:fetchConfig")).respond_with(ResponseTemplate::new(200).set_body_json(crate::support::aicode_config(json!({"models":{"fixture-model":{"displayName":"Gemini","quotaInfo":{"remainingFraction":remaining,"resetTime":"2099-01-01T00:00:00Z"}},"other-model":{"displayName":"Claude","quotaInfo":{"remainingFraction":0.8,"resetTime":"2099-01-01T00:00:00Z"}}}})))).mount(server).await;
    Mock::given(path("/v1alpha:fetchQuotaStatus")).respond_with(ResponseTemplate::new(200).set_delay(delay).set_body_json(json!({"buckets":[{"model":{"modelId":"fixture-model"},"remainingFraction":remaining,"resetTime":"2099-01-01T00:00:00Z"},{"model":{"modelId":"other-model"},"remainingFraction":0.8,"resetTime":"2099-01-01T00:00:00Z"}],"quotaSummary": json!({"groups":[{"displayName":"Gemini Models","buckets":[{"bucketId":"gemini-weekly","displayName":"Weekly","refreshWindowLabel":"weekly","remainingFraction":0.9,"resetTime":"2099-01-01T00:00:00Z"},{"bucketId":"gemini-5h","displayName":"Five hour","refreshWindowLabel":"5h","remainingFraction":remaining,"resetTime":"2099-01-01T00:00:00Z"}]},{"displayName":"Claude and GPT models","buckets":[{"bucketId":"3p-weekly","displayName":"Weekly","refreshWindowLabel":"weekly","remainingFraction":0.8,"resetTime":"2099-01-01T00:00:00Z"}]}]})}))).mount(server).await;
}

#[tokio::test]
async fn concurrent_refreshes_share_queries_and_reuse_confirmed_catalog() {
    let server = MockServer::start().await;
    crate::support::projectless(&server).await;
    upstream(&server, json!(0.5), Duration::from_millis(100)).await;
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
    for result in futures::future::join_all((0..8).map(|_| f.quota.refresh(&id))).await {
        result.unwrap();
    }
    assert_eq!(server.received_requests().await.unwrap().len(), 4);
    f.quota.refresh(&id).await.unwrap();
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 7);
    assert_eq!(
        requests
            .iter()
            .filter(|r| r.url.path() == "/v1alpha:fetchConfig")
            .count(),
        1
    );
    assert_eq!(
        f.quota.read(&id).await.unwrap().plan_type.as_deref(),
        Some("g1-pro-tier")
    );
}

#[tokio::test]
async fn cancelling_refresh_owner_allows_waiter_to_finish() {
    let server = MockServer::start().await;
    crate::support::projectless(&server).await;
    upstream(&server, json!(0.5), Duration::from_millis(150)).await;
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
    let run = || {
        let quota = f.quota.clone();
        let id = id.clone();
        tokio::spawn(async move { quota.refresh(&id).await })
    };
    let owner = run();
    tokio::time::timeout(Duration::from_secs(3), async {
        while !server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .any(|r| r.url.path() == "/v1alpha:fetchQuotaStatus")
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let waiter = run();
    tokio::task::yield_now().await;
    owner.abort();
    assert!(owner.await.unwrap_err().is_cancelled());
    tokio::time::timeout(Duration::from_secs(3), waiter)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(!f.quota.read(&id).await.unwrap().windows.is_empty());
}

#[tokio::test]
async fn rate_limited_account_does_not_block_other_accounts_and_respects_retry_after() {
    let server = MockServer::start().await;
    crate::support::projectless(&server).await;
    upstream(&server, json!(0.5), Duration::ZERO).await;
    Mock::given(path("/v1alpha:fetchLicenses"))
        .and(wiremock::matchers::header(
            "authorization",
            "Bearer fixture-access",
        ))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "1200"))
        .with_priority(1)
        .expect(1)
        .up_to_n_times(1)
        .mount(&server)
        .await;
    let f = Fixture::with_two_accounts(&server.uri());
    let id = f
        .store
        .primary()
        .loaded
        .lock()
        .unwrap()
        .account
        .id()
        .clone();
    f.quota.reconcile(&CancellationToken::new()).await.unwrap();
    assert!(f.store.primary().quota.lock().unwrap().is_none());
    assert!(
        !f.quota
            .read(&gateway_core::account::ProviderAccountId::new("acct_standby").unwrap())
            .await
            .unwrap()
            .windows
            .is_empty()
    );
    let count = server.received_requests().await.unwrap().len();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(1199)).await;
    tokio::time::resume();
    assert!(f.quota.refresh(&id).await.is_err());
    assert_eq!(server.received_requests().await.unwrap().len(), count);
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(2)).await;
    tokio::time::resume();
    f.quota.refresh(&id).await.unwrap();
    assert!(!f.quota.read(&id).await.unwrap().windows.is_empty());
}

#[tokio::test]
async fn configuration_failure_preserves_successful_quota_and_can_recover() {
    let server = MockServer::start().await;
    crate::support::projectless(&server).await;
    upstream(&server, json!(0.5), Duration::ZERO).await;
    Mock::given(path("/v1alpha:fetchConfig"))
        .respond_with(ResponseTemplate::new(503))
        .with_priority(1)
        .expect(1)
        .up_to_n_times(1)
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
    f.quota.refresh(&id).await.unwrap();
    let quota = f.quota.read(&id).await.unwrap();
    assert_eq!(quota.plan_type.as_deref(), Some("g1-pro-tier"));
    assert!(!quota.windows.is_empty());
    assert!(f.catalog.catalogs().await.unwrap().is_empty());
    f.catalog
        .account_models(&id, CatalogQuery::Refresh)
        .await
        .unwrap();
    assert!(!f.catalog.catalogs().await.unwrap().is_empty());
    assert_eq!(
        f.quota.read(&id).await.unwrap().observed_at,
        quota.observed_at
    );
}

#[tokio::test]
async fn windows_attribute_native_providers_and_experience_aliases_without_parsing_names() {
    use gateway_admin::model::provider_credentials::QuotaLocalUsageAttribution::{
        Models, Unavailable,
    };
    let server = MockServer::start().await;
    crate::support::projectless(&server).await;
    Mock::given(path("/v1alpha:fetchLicenses"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"licenses":[{"userTier":"g1-pro-tier","tierDisplayName":"Google AI Pro"}]}),
        ))
        .mount(&server)
        .await;
    Mock::given(path("/v1alpha:fetchConfig"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"availableExperiences":[
            {"name":"neon","model":{"modelId":"shared","displayName":"Neon","modelProvider":"GOOGLE"}},
            {"name":"orchestrator-alias","model":{"modelId":"shared","displayName":"Orchestrator (Neon)","modelProvider":1}},
            {"name":"hydrogen","model":{"modelId":"hydrogen","displayName":"Hydrogen","modelProvider":"ANTHROPIC"}},
            {"name":"helium","model":{"modelId":"helium","displayName":"Helium","modelProvider":2}},
            {"name":"gpt-oss","model":{"modelId":"gpt-oss","displayName":"GPT-OSS","modelProvider":"OPENAI"}},
            {"name":"openai-alias","model":{"modelId":"gpt-oss","modelProvider":4}},
            {"name":"unknown-provider","model":{"displayName":"Gemini Pro","modelProvider":"FUTURE"}},
            {"name":"missing-provider","model":{"displayName":"Claude"}},
            {"name":"other-provider","model":{"displayName":"Other","modelProvider":"OTHER"}}
        ]}))).mount(&server).await;
    let group = |description: &str, name: &str| {
        json!({
            "displayName":name, "description":description,
            "buckets":(["5h", "weekly"].map(|window| json!({
                "bucketId":format!("{name}-{window}"), "displayName":window, "refreshWindowLabel":window,
                "remainingFraction":0.8
            })))
        })
    };
    Mock::given(path("/v1alpha:fetchQuotaStatus"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"quotaSummary":{"groups":[
                group("Models within this group: Gemini Flash, Gemini Pro", "gemini"),
                group("Models within this group: Claude Opus, Claude Sonnet, GPT-OSS", "3p"),
                group("Models within this group: Neon", "unknown")
            ]}})),
        )
        .mount(&server)
        .await;
    let f = Fixture::new(&server.uri());
    let account = f.store.primary().loaded.lock().unwrap().account.clone();
    f.quota.refresh(account.id()).await.unwrap();
    let view = f.quota.read(account.id()).await.unwrap();
    let models = |ids| {
        Models(QuotaModelGroup {
            ids,
            usage_since: None,
            denied_until: None,
        })
    };
    for (group, attribution) in [
        (
            "gemini",
            models(["neon", "orchestrator-alias"].map(str::to_owned).into()),
        ),
        (
            "3p",
            models(
                ["hydrogen", "helium", "gpt-oss", "openai-alias"]
                    .map(str::to_owned)
                    .into(),
            ),
        ),
        ("unknown", Unavailable),
    ] {
        for window in ["5h", "weekly"] {
            let key = format!("{group}-{window}");
            assert_eq!(
                view.windows
                    .iter()
                    .find(|w| w.key == key)
                    .unwrap()
                    .local_usage_attribution,
                attribution
            );
        }
    }
}

pub(super) async fn two_groups(server: &MockServer, delay: Duration) {
    Mock::given(path("/v1alpha:fetchLicenses"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"licenses":[{"userTier":"fixture-tier","tierDisplayName":"Fixture"}]}),
        ))
        .mount(server)
        .await;
    Mock::given(path("/v1alpha:fetchConfig"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(crate::support::aicode_config(
                json!({"models":{
                    "fixture-model":{"displayName":"Gemini Neon","modelProvider":"GOOGLE"},
                    "neon-low":{"displayName":"Gemini Neon (Low)","modelProvider":"GOOGLE"},
                    "claude":{"displayName":"Claude","modelProvider":"ANTHROPIC"}
                }}),
            )),
        )
        .mount(server)
        .await;
    Mock::given(path("/v1alpha:fetchQuotaStatus"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(delay)
                .set_body_json(two_group_quota()),
        )
        .mount(server)
        .await;
}

pub(super) fn two_group_quota() -> serde_json::Value {
    let groups = [
        ("gemini", "Gemini Flash, Gemini Pro"),
        ("3p", "Claude Opus, Claude Sonnet, GPT-OSS"),
    ]
    .map(|(id, model)| {
        json!({
            "displayName":id, "description":format!("Models within this group: {model}"),
            "buckets":(["5h","weekly"].map(|period| json!({"bucketId":format!("{id}-{period}"),
                "displayName":period,"refreshWindowLabel":period,"remainingFraction":0.8})))
        })
    });
    json!({"quotaSummary":{"groups":groups}})
}

#[tokio::test]
async fn real_quota_rejection_blocks_siblings_and_all_groups_exhaust_the_account() {
    use gateway_core::{
        account::QuotaAccessState, engine::provider::Provider, error::ProviderErrorKind,
    };
    let server = MockServer::start().await;
    crate::support::projectless(&server).await;
    two_groups(&server, Duration::ZERO).await;
    let f = Fixture::new(&server.uri());
    f.store
        .background_refresh
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let account = f.store.primary().loaded.lock().unwrap().account.clone();
    f.quota.refresh(account.id()).await.unwrap();
    let first = f.quota.read(account.id()).await.unwrap().observed_at;
    Mock::given(path("/v1alpha:generateContent"))
        .respond_with(ResponseTemplate::new(429).set_body_json(json!({"error":{"code":429,"status":"RESOURCE_EXHAUSTED","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"QUOTA_EXHAUSTED"}]}})))
        .expect(1).mount(&server).await;
    use futures::TryStreamExt;
    let result = f
        .provider
        .clone()
        .execute(
            crate::support::request(false),
            crate::support::context(
                crate::profile::Selection::default()
                    .resolve("2.34.0", None)
                    .frozen(),
                CancellationToken::new(),
            ),
        )
        .await;
    let error = result.unwrap().try_collect::<Vec<_>>().await.unwrap_err();
    assert_eq!(error.kind(), ProviderErrorKind::QuotaExhausted);
    for (model, exhausted) in [
        ("fixture-model", true),
        ("neon-low", true),
        ("claude", false),
    ] {
        assert_eq!(
            f.quota
                .scheduling(std::slice::from_ref(&account), model, None)
                .await
                .unwrap()[account.id()]
            .exhausted,
            exhausted,
            "{model}"
        );
    }
    let facts = f
        .quota
        .peer_model_facts(&[crate::support::account_record()])
        .await
        .unwrap();
    assert_eq!(
        facts[account.id().as_str()].models["neon-low"]
            .unwrap()
            .state
            .access(),
        QuotaAccessState::Exhausted
    );
    assert_eq!(
        f.store
            .primary()
            .quota
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .state
            .access(),
        QuotaAccessState::Allowed
    );
    let now = SystemTime::now();
    let until = now + Duration::from_secs(90);
    assert!(
        !f.quota
            .record_group_rejection(&account, "unknown", now, until)
            .await
            .unwrap()
    );
    assert!(
        f.quota
            .record_group_rejection(&account, "claude", now, until)
            .await
            .unwrap()
    );
    let state = f
        .store
        .primary()
        .quota
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .state;
    assert!(state.is_exhausted_at(now));
    assert!(!state.is_exhausted_at(until));
    assert_eq!(state.exhaustion_deadline(), Some(until));
    let view = f.quota.read(account.id()).await.unwrap();
    assert!(view.limit_reached);
    assert_eq!(view.observed_at, first);
    assert!(
        view.windows
            .iter()
            .all(|w| w.used_percent.is_some_and(|v| (v - 20.0).abs() < 0.01))
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 5);
}

fn model_group(
    window: &gateway_admin::model::provider_credentials::ProviderQuotaWindow,
) -> &QuotaModelGroup {
    let QuotaLocalUsageAttribution::Models(group) = &window.local_usage_attribution else {
        panic!("expected model group");
    };
    group
}

#[tokio::test]
async fn completed_sibling_probe_unblocks_generation_without_refreshing_quota() {
    use crate::support::{context, diagnostic_context, model_request};
    use futures::TryStreamExt;
    use gateway_core::{
        engine::{probe::AccountProbeTarget, provider::Provider},
        error::ProviderErrorKind,
    };
    let server = MockServer::start().await;
    crate::support::projectless(&server).await;
    two_groups(&server, Duration::ZERO).await;
    let f = Fixture::new(&server.uri());
    f.store
        .background_refresh
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let account = f.store.primary().loaded.lock().unwrap().account.clone();
    f.quota.refresh(account.id()).await.unwrap();
    let sampled = f.quota.read(account.id()).await.unwrap().observed_at;
    let regular = || {
        context(
            crate::profile::Selection::default()
                .resolve("2.34.0", None)
                .frozen(),
            CancellationToken::new(),
        )
    };
    let probe = || diagnostic_context(AccountProbeTarget::ConnectionTest(account.id().clone()));
    let route = || Mock::given(path("/v1alpha:generateContent"));
    let rejection = route()
        .respond_with(ResponseTemplate::new(429).set_body_json(json!({
            "error":{"code":429,"status":"RESOURCE_EXHAUSTED","details":[{
                "@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"QUOTA_EXHAUSTED",
                "metadata":{"quotaResetDelay":"93h57m51s"}
            }]}
        })))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let error = f
        .provider
        .clone()
        .execute(model_request(false, "fixture-model"), regular())
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ProviderErrorKind::QuotaExhausted);
    drop(rejection);
    let Err(blocked) = f
        .provider
        .clone()
        .execute(model_request(false, "neon-low"), regular())
        .await
    else {
        panic!("sibling should have been rejected locally");
    };
    assert_eq!(blocked.kind(), ProviderErrorKind::AccountPoolQuotaExhausted);
    let view = f.quota.read(account.id()).await.unwrap();
    let saved_limit = || {
        f.store
            .primary()
            .quota
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .state
            .group_limited_until()
    };
    let until = model_group(&view.windows[0]).denied_until.unwrap();
    assert_eq!(saved_limit(), Some(until.into()));
    assert!(until > chrono::Utc::now() + chrono::Duration::hours(90));
    assert_eq!(model_group(&view.windows[1]).denied_until, Some(until));
    assert!(model_group(&view.windows[2]).denied_until.is_none());
    let ok = json!({"candidates":[{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}]});
    let mut paid = ok.clone();
    paid["creditUsageMetadata"] =
        json!({"remainingCredits":[{"creditType":"GOOGLE_ONE_AI","creditAmount":"42"}]});
    for body in [json!({"promptFeedback":{"blockReason":"SAFETY"}}), paid] {
        let _scope = route()
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(1)
            .mount_as_scoped(&server)
            .await;
        f.provider
            .clone()
            .execute(model_request(false, "neon-low"), probe())
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        let view = f.quota.read(account.id()).await.unwrap();
        assert_eq!(model_group(&view.windows[0]).denied_until, Some(until));
    }
    route()
        .respond_with(ResponseTemplate::new(200).set_body_json(ok))
        .expect(2)
        .mount(&server)
        .await;
    for ctx in [probe(), regular()] {
        f.provider
            .clone()
            .execute(model_request(false, "neon-low"), ctx)
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
    }
    let view = f.quota.read(account.id()).await.unwrap();
    assert_eq!(saved_limit(), None);
    assert_eq!(view.observed_at, sampled);
    assert_eq!(view.credits.unwrap().balance.as_deref(), Some("42"));
    assert!(
        view.windows
            .iter()
            .all(|w| model_group(w).denied_until.is_none())
    );
    assert_eq!(
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path() == "/v1alpha:fetchQuotaStatus")
            .count(),
        1
    );
}

#[tokio::test]
async fn probe_preserves_newer_denials_other_groups_and_credit_eligible_blocks() {
    let server = MockServer::start().await;
    crate::support::projectless(&server).await;
    two_groups(&server, Duration::ZERO).await;
    let f = Fixture::new(&server.uri());
    let account = f.store.primary().loaded.lock().unwrap().account.clone();
    f.quota.refresh(account.id()).await.unwrap();
    let start = SystemTime::now();
    let until = start + Duration::from_secs(300);
    for model in ["fixture-model", "claude"] {
        assert!(
            f.quota
                .record_group_rejection(&account, model, SystemTime::now(), until)
                .await
                .unwrap()
        );
    }
    let later = SystemTime::now() + Duration::from_millis(1);
    let credits = account.clone().with_auto_use_quota_credits(true);
    assert!(
        !f.quota
            .record_successful_probe(&account, "neon-low", start)
            .await
            .unwrap()
    );
    assert!(
        !f.quota
            .record_successful_probe(&credits, "neon-low", later)
            .await
            .unwrap()
    );
    assert!(f.quota.read(account.id()).await.unwrap().limit_reached);
    assert!(
        f.quota
            .record_successful_probe(&account, "neon-low", later)
            .await
            .unwrap()
    );
    let view = f.quota.read(account.id()).await.unwrap();
    assert!(!view.limit_reached);
    assert!(model_group(&view.windows[0]).denied_until.is_none());
    assert_eq!(
        model_group(&view.windows[2]).denied_until,
        Some(until.into())
    );
}

#[tokio::test]
async fn early_reset_advances_only_that_bucket_once_and_preserves_post_reset_usage() {
    let server = MockServer::start().await;
    crate::support::projectless(&server).await;
    two_groups(&server, Duration::ZERO).await;
    let f = Fixture::new(&server.uri());
    let account = f.store.primary().loaded.lock().unwrap().account.clone();
    let now = chrono::Utc::now();
    let reset = now + chrono::Duration::days(4);
    let past = now - chrono::Duration::minutes(1);
    for (i, remaining) in [0.9, 1.0, 1.0, 0.99].into_iter().enumerate() {
        let short = if i == 0 {
            past
        } else {
            now + chrono::Duration::hours(4)
        };
        Mock::given(path("/v1alpha:fetchQuotaStatus"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"quotaSummary":{"groups":[
                {"displayName":"Gemini","buckets":[
                    {"bucketId":"gemini-weekly","displayName":"weekly","refreshWindowLabel":"weekly","remainingFraction":remaining,"resetTime":reset},
                    {"bucketId":"gemini-5h","displayName":"5h","refreshWindowLabel":"5h","remainingFraction":0.7,"resetTime":short}
                ]}
            ]}}))).with_priority(u8::try_from(i+1).unwrap()).up_to_n_times(1).expect(1).mount(&server).await;
    }
    let mut since = None;
    for i in 0..4 {
        f.quota.refresh(account.id()).await.unwrap();
        let view = f.quota.read(account.id()).await.unwrap();
        if i == 1 {
            since = view.observed_at;
            assert!(since.is_some_and(|start| start >= now));
        }
        assert_eq!(model_group(&view.windows[0]).usage_since, since);
        assert_eq!(
            model_group(&view.windows[1]).usage_since,
            (i > 0).then_some(past)
        );
    }
}

#[tokio::test]
async fn an_exhausted_window_blocks_its_group_until_every_empty_window_resets() {
    let server = MockServer::start().await;
    crate::support::projectless(&server).await;
    two_groups(&server, Duration::ZERO).await;
    let f = Fixture::new(&server.uri());
    let account = f.store.primary().loaded.lock().unwrap().account.clone();
    let now = SystemTime::now();
    let at = |seconds| chrono::DateTime::<chrono::Utc>::from(now + Duration::from_secs(seconds));
    let bucket = |id: &str, window: &str, fraction, seconds| json!({"bucketId":format!("{id}-{window}"),"displayName":window,"refreshWindowLabel":window,"remainingFraction":fraction,"resetTime":at(seconds)});
    let groups = json!({"groups":[
        {"displayName":"Gemini","description":"Models within this group: Gemini Neon","buckets":[bucket("gemini","5h",0.0,80),bucket("gemini","weekly",0.0,240)]},
        {"displayName":"Claude","description":"Models within this group: Claude","buckets":[bucket("3p","5h",0.9,50),bucket("3p","weekly",0.0,120)]}
    ]});
    Mock::given(path("/v1alpha:fetchQuotaStatus"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"quotaSummary": groups})))
        .with_priority(1)
        .mount(&server)
        .await;
    f.quota.refresh(account.id()).await.unwrap();
    let facts = f
        .quota
        .peer_model_facts(&[crate::support::account_record()])
        .await
        .unwrap();
    let models = &facts[account.id().as_str()].models;
    for (model, seconds) in [("fixture-model", 240), ("neon-low", 240), ("claude", 120)] {
        let block = models[model].unwrap();
        assert!(block.state.is_exhausted_at(now));
        assert_eq!(block.valid_until, SystemTime::from(at(seconds)));
    }
    let state = f
        .store
        .primary()
        .quota
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .state;
    assert_eq!(state.exhaustion_deadline(), Some(SystemTime::from(at(120))));
    assert_eq!(state.reset_at(), state.exhaustion_deadline());
}

#[tokio::test]
async fn a_model_listed_in_two_groups_cannot_exhaust_either_group() {
    let server = MockServer::start().await;
    crate::support::projectless(&server).await;
    upstream(&server, json!(0.0), Duration::ZERO).await;
    Mock::given(path("/v1alpha:fetchConfig"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"availableExperiences":[
            {"name":"fixture-model","model":{"modelId":"fixture-model","modelProvider":"GOOGLE"}},
            {"name":"other-model","model":{"modelId":"other-model","modelProvider":"ANTHROPIC"}}
        ]}))).with_priority(1).mount(&server).await;
    let groups=["5h","weekly"].map(|names| json!({"displayName":names,
        "description":format!("Models within this group: {names}"),
        "buckets":[{"bucketId":format!("gemini-{names}"),"displayName":"Weekly","refreshWindowLabel":"weekly","remainingFraction":0.8}]
    }));
    Mock::given(path("/v1alpha:fetchQuotaStatus"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"quotaSummary":{"groups":groups},"buckets":[{"model":{"modelId":"fixture-model"},"remainingFraction":0,"resetTime":"2099-01-01T00:00:00Z"},{"model":{"modelId":"other-model"},"remainingFraction":0.8,"resetTime":"2099-01-01T00:00:00Z"}]})))
        .with_priority(1)
        .mount(&server)
        .await;
    let f = Fixture::new(&server.uri());
    let account = f.store.primary().loaded.lock().unwrap().account.clone();
    f.quota.refresh(account.id()).await.unwrap();
    let at = SystemTime::now();
    assert!(
        !f.quota
            .record_group_rejection(&account, "fixture-model", at, at + Duration::from_secs(60))
            .await
            .unwrap()
    );
    assert!(!f.quota.read(account.id()).await.unwrap().limit_reached);
    for (model, blocked) in [("fixture-model", true), ("other-model", false)] {
        assert_eq!(
            f.quota
                .scheduling(std::slice::from_ref(&account), model, None)
                .await
                .unwrap()[account.id()]
            .exhausted,
            blocked
        );
    }
}

#[tokio::test]
async fn in_flight_quota_query_keeps_newer_rejections_until_a_later_query() {
    let server = MockServer::start().await;
    crate::support::projectless(&server).await;
    two_groups(&server, Duration::ZERO).await;
    let f = Fixture::new(&server.uri());
    let account = f.store.primary().loaded.lock().unwrap().account.clone();
    f.quota.refresh(account.id()).await.unwrap();
    server.reset().await;
    crate::support::projectless(&server).await;
    two_groups(&server, Duration::from_millis(150)).await;
    let id = account.id().clone();
    let service = f.quota.clone();
    let pending = tokio::spawn(async move { service.refresh(&id).await });
    tokio::time::timeout(Duration::from_secs(3), async {
        while !server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .any(|r| r.url.path() == "/v1alpha:fetchQuotaStatus")
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let at = SystemTime::now();
    let until = at + Duration::from_secs(300);
    let (a, b) = tokio::join!(
        f.quota
            .record_group_rejection(&account, "neon-low", at, until),
        f.quota
            .record_group_rejection(&account, "claude", at, until)
    );
    assert!(a.unwrap() && b.unwrap());
    pending.await.unwrap().unwrap();
    assert!(f.quota.read(account.id()).await.unwrap().limit_reached);
    f.quota.refresh(account.id()).await.unwrap();
    assert!(!f.quota.read(account.id()).await.unwrap().limit_reached);
    // 更新的全量观测已覆盖迟到的拒绝，反馈端也不应再回退到单模型冷却
    assert!(
        f.quota
            .record_group_rejection(&account, "neon-low", at, until)
            .await
            .unwrap()
    );
    assert!(
        !f.quota
            .scheduling(std::slice::from_ref(&account), "neon-low", None)
            .await
            .unwrap()[account.id()]
        .exhausted
    );
}

#[tokio::test]
async fn platform_query_settings_select_new_accounts_in_a_mixed_commit() {
    use gateway_admin::ports::provider::AccountFactsChange;
    use gateway_core::account::{OpaqueProviderData, ProviderAccountId};
    let f = Fixture::new("http://127.0.0.1");
    let bundle =
        provider_antigravity::initialize(f.store.ports(), std::env::temp_dir(), Default::default())
            .await
            .unwrap();
    for (settings, valid) in [
        (json!({}), true),
        (json!({"backgroundRefresh":false}), true),
        (json!({"backgroundRefresh":null}), false),
        (
            json!({"backgroundRefresh": false, "warmupEnabled": true, "warmupCron":"50 6 * * MON-FRI","warmupModels":["gemini","claude"],"warmupPrompts":["Hi?"]}),
            true,
        ),
        (json!({"unknown":false}), false),
    ] {
        assert_eq!(
            bundle
                .admin
                .validate_settings(&OpaqueProviderData::new(
                    settings.as_object().unwrap().clone()
                ))
                .is_ok(),
            valid
        );
    }
    for (settings, field) in [
        (
            json!({"warmupEnabled":true,"warmupModels":["gemini"]}),
            "warmupCron",
        ),
        (json!({"warmupModels":["a","a"]}), "warmupModels"),
        (json!({"warmupModels":["a"," "]}), "warmupModels"),
        (json!({"warmupEnabled":"yes"}), "warmupEnabled"),
        (json!({"warmupPrompts":[""]}), "warmupPrompts"),
    ] {
        let error = bundle
            .admin
            .validate_settings(&OpaqueProviderData::new(
                settings.as_object().unwrap().clone(),
            ))
            .unwrap_err();
        let problem = error.public_problem().unwrap();
        assert_eq!(problem.status, 422);
        assert_eq!(problem.type_uri, "/problems/validation");
        assert_eq!(
            serde_json::to_value(problem).unwrap()["errors"][0]["pointer"],
            format!("/providerSettings/antigravity/{field}")
        );
    }
    let ids = ["acct_existing", "acct_created"].map(|id| ProviderAccountId::new(id).unwrap());
    let created = [ids[1].clone()].into_iter().collect();
    let change = AccountFactsChange {
        ids: &ids,
        created_ids: &created,
    };
    assert_eq!(bundle.admin.quota_observation_targets(change).await, ids);
    f.store
        .background_refresh
        .store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        bundle.admin.quota_observation_targets(change).await,
        ids[1..]
    );
}

#[tokio::test]
async fn passive_queries_allow_initial_and_explicit_observations() {
    let server = MockServer::start().await;
    crate::support::projectless(&server).await;
    upstream(&server, json!(0.5), Duration::ZERO).await;
    let f = Fixture::new(&server.uri());
    f.store
        .background_refresh
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let account = f.store.primary();
    *account.catalog.lock().unwrap() = None;
    let current = account.loaded.lock().unwrap().account.clone();
    let id = current.id();
    let cancel = CancellationToken::new();
    f.catalog.reconcile(&cancel).await.unwrap();
    f.quota.reconcile(&cancel).await.unwrap();
    assert!(
        f.catalog
            .account_models(id, CatalogQuery::Read)
            .await
            .unwrap()
            .models
            .is_empty()
    );
    assert!(server.received_requests().await.unwrap().is_empty());

    f.catalog.account_changed(id, true).await.unwrap();
    f.quota.refresh(id).await.unwrap();
    assert!(
        !f.catalog
            .account_models(id, CatalogQuery::Read)
            .await
            .unwrap()
            .models
            .is_empty()
    );
    let requests = server.received_requests().await.unwrap();
    let first = requests.len();
    for path in [
        "/v1alpha:fetchLicenses",
        "/v1alpha:fetchConfig",
        "/v1alpha:fetchQuotaStatus",
    ] {
        assert_eq!(
            requests.iter().filter(|r| r.url.path() == path).count(),
            1,
            "{path}"
        );
    }
    let stale = SystemTime::now() - Duration::from_secs(7200);
    account.quota.lock().unwrap().as_mut().unwrap().observed_at = stale;
    account
        .catalog
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .0
        .observed_at = stale;
    *account.last_generation.lock().unwrap() = Some(SystemTime::now());
    f.catalog.reconcile(&cancel).await.unwrap();
    f.quota.reconcile(&cancel).await.unwrap();
    assert_eq!(server.received_requests().await.unwrap().len(), first);
    assert!(
        !f.catalog
            .account_models(id, CatalogQuery::Refresh)
            .await
            .unwrap()
            .models
            .is_empty()
    );
    f.quota.refresh(id).await.unwrap();
    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests
            .iter()
            .filter(|r| r.url.path() == "/v1alpha:fetchQuotaStatus")
            .count(),
        2
    );
    assert!(
        requests[first..]
            .iter()
            .any(|r| r.url.path() == "/v1alpha:fetchConfig")
    );
}

#[tokio::test]
async fn background_refresh_requires_new_generation_and_an_aged_snapshot() {
    let server = MockServer::start().await;
    crate::support::projectless(&server).await;
    upstream(&server, json!(0.5), Duration::ZERO).await;
    let f = Fixture::new(&server.uri());
    let account = f.store.primary();
    let cancel = CancellationToken::new();
    f.quota.reconcile(&cancel).await.unwrap();
    let initial = account.quota.lock().unwrap().clone().unwrap();
    let queries = || async {
        server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.url.path() == "/v1alpha:fetchQuotaStatus")
            .count()
    };
    assert_eq!(queries().await, 1);

    *account.last_generation.lock().unwrap() = Some(SystemTime::now());
    f.quota.reconcile(&cancel).await.unwrap();
    assert_eq!(queries().await, 1);

    let old = initial.observed_at - Duration::from_secs(900);
    account.quota.lock().unwrap().as_mut().unwrap().observed_at = old;
    *account.last_generation.lock().unwrap() = Some(old - Duration::from_secs(1));
    f.quota.read(&initial.account_id).await.unwrap();
    f.quota.reconcile(&cancel).await.unwrap();
    assert_eq!(queries().await, 1);

    *account.last_generation.lock().unwrap() = Some(SystemTime::now());
    f.quota.reconcile(&cancel).await.unwrap();
    f.quota.reconcile(&cancel).await.unwrap();
    assert_eq!(queries().await, 2);
    f.quota.refresh(&initial.account_id).await.unwrap();
    assert_eq!(queries().await, 3);
}

async fn gemini_reset(server: &MockServer, remaining: Option<f64>, ago: u64) {
    let reset = chrono::DateTime::<chrono::Utc>::from(SystemTime::now() - Duration::from_secs(ago));
    let summary = json!({"groups":[
        {"displayName":"Gemini","description":"Models within this group: Gemini Neon","buckets":[
            {"bucketId":"gemini-5h","displayName":"5h","refreshWindowLabel":"5h","remainingFraction":remaining,"resetTime":reset}
        ]},
        {"displayName":"Claude","description":"Models within this group: Claude","buckets":[
            {"bucketId":"3p-weekly","displayName":"weekly","refreshWindowLabel":"weekly","remainingFraction":0.8,"resetTime":"2099-01-01T00:00:00Z"}
        ]}
    ]});
    Mock::given(path("/v1alpha:fetchQuotaStatus"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"quotaSummary": summary})))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(server)
        .await;
}

#[tokio::test]
async fn used_group_windows_refresh_after_reset_without_generation() {
    use std::sync::atomic::Ordering;

    let server = MockServer::start().await;
    crate::support::projectless(&server).await;
    two_groups(&server, Duration::ZERO).await;
    let f = Fixture::new(&server.uri());
    let account = f.store.primary();
    let current = account.loaded.lock().unwrap().account.clone();
    let last_observed = || account.quota.lock().unwrap().as_ref().unwrap().observed_at;
    let cancel = CancellationToken::new();
    for (remaining, ago, due) in [
        (Some(0.0), 30, false),
        (Some(0.0), 180, true),
        (Some(0.5), 180, true),
        (Some(1.0), 180, false),
        (None, 180, true),
    ] {
        gemini_reset(&server, remaining, ago).await;
        f.quota.refresh(current.id()).await.unwrap();
        // 刚查过的上游即使仍返回旧窗口，也不立即重复查询
        let fresh = last_observed();
        f.quota.reconcile(&cancel).await.unwrap();
        assert_eq!(last_observed(), fresh);
        // 模拟重置前已保存的快照，其他额度组可用，之后没有生成请求
        let observed = fresh - Duration::from_secs(900);
        {
            let mut quota = account.quota.lock().unwrap();
            let snapshot = quota.as_mut().unwrap();
            assert!(!snapshot.state.is_exhausted());
            snapshot.observed_at = observed;
        }
        f.store.background_refresh.store(false, Ordering::SeqCst);
        f.quota.reconcile(&cancel).await.unwrap();
        assert_eq!(last_observed(), observed);
        f.store.background_refresh.store(true, Ordering::SeqCst);
        f.quota.reconcile(&cancel).await.unwrap();
        let after = last_observed();
        assert_eq!(after > observed, due);
        if due {
            let quota = f.quota.read(current.id()).await.unwrap();
            assert!((quota.windows[0].used_percent.unwrap() - 20.0).abs() < 0.01);
        }
        f.quota.reconcile(&cancel).await.unwrap();
        assert_eq!(last_observed(), after);
    }
}

#[tokio::test]
async fn failed_window_refresh_preserves_quota_and_defers_retry() {
    let server = MockServer::start().await;
    crate::support::projectless(&server).await;
    two_groups(&server, Duration::ZERO).await;
    gemini_reset(&server, Some(0.0), 180).await;
    let f = Fixture::new(&server.uri());
    let account = f.store.primary();
    let cancel = CancellationToken::new();
    f.quota.reconcile(&cancel).await.unwrap();
    let observed = SystemTime::now() - Duration::from_secs(900);
    account.quota.lock().unwrap().as_mut().unwrap().observed_at = observed;
    Mock::given(path("/v1alpha:fetchQuotaStatus"))
        .respond_with(ResponseTemplate::new(503))
        .with_priority(1)
        .mount(&server)
        .await;
    f.quota.reconcile(&cancel).await.unwrap();
    let requests = server.received_requests().await.unwrap().len();
    f.quota.reconcile(&cancel).await.unwrap();
    assert_eq!(server.received_requests().await.unwrap().len(), requests);
    assert_eq!(
        account.quota.lock().unwrap().as_ref().unwrap().observed_at,
        observed
    );
}

#[tokio::test]
async fn exhausted_quota_is_rechecked_when_due_even_without_generation() {
    use gateway_core::account::QuotaEvidence;
    let server = MockServer::start().await;
    crate::support::projectless(&server).await;
    upstream(&server, json!(0.5), Duration::ZERO).await;
    let f = Fixture::new(&server.uri());
    let account = f.store.primary();
    let cancel = CancellationToken::new();
    f.quota.reconcile(&cancel).await.unwrap();
    let now = SystemTime::now();
    let old = now - Duration::from_secs(600);
    for (observed, reset, due) in [
        (old, Some(now + Duration::from_secs(300)), false),
        (old, Some(now), true),
        (now, None, false),
        (old, None, true),
    ] {
        {
            let mut loaded = account.loaded.lock().unwrap();
            loaded.account = loaded.account.clone().with_account_facts(
                true,
                CredentialState::Ready,
                QuotaState::exhausted(QuotaEvidence::UsageLimitReached, observed, reset),
                None,
                None,
            );
        }
        f.quota.reconcile(&cancel).await.unwrap();
        assert_eq!(
            account
                .loaded
                .lock()
                .unwrap()
                .account
                .quota()
                .is_exhausted(),
            !due
        );
    }
}

#[tokio::test]
async fn quota_and_catalog_refresh_use_current_global_identity() {
    let server = MockServer::start().await;
    crate::support::projectless(&server).await;
    upstream(&server, json!(0.5), Duration::ZERO).await;
    let f = Fixture::new(&server.uri());
    let account = f.store.primary().loaded.lock().unwrap().account.clone();
    for (client, platform, version, user_agent) in [
        (
            "desktop",
            "macos",
            "2.43.0",
            "antigravity/hub/2.43.0 (aidev_client; os_type=darwin; arch=arm64)",
        ),
        (
            "cli",
            "linux",
            "9.8.7",
            "antigravity/cli/9.8.7 (aidev_client; os_type=linux; arch=amd64; auth_method=consumer)",
        ),
        (
            "cli",
            "linux",
            "1.6.1",
            "antigravity/cli/1.6.1 (aidev_client; os_type=linux; arch=amd64; auth_method=consumer)",
        ),
    ] {
        *f.store.request_profile.lock().unwrap() = Some(crate::profile::object(
            json!({"client":client,"platform":platform,"versionMode":"fixed","clientVersion":version,"arch":null}),
        ));
        let before = server.received_requests().await.unwrap().len();
        f.quota.refresh(account.id()).await.unwrap();
        f.catalog
            .account_models(account.id(), CatalogQuery::Refresh)
            .await
            .unwrap();
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len() - before, if before == 0 { 6 } else { 5 });
        for request in &requests[before..] {
            if request.url.path() == "/v1internal:loadCodeAssist" {
                assert_eq!(request.method, "POST");
                assert_eq!(request.headers["user-agent"], user_agent);
                assert_eq!(request.headers["x-aicode-account-track"], "consumer");
                continue;
            }
            assert_eq!(request.method, "GET");
            assert!(matches!(
                request.url.path(),
                "/v1alpha:fetchLicenses" | "/v1alpha:fetchQuotaStatus" | "/v1alpha:fetchConfig"
            ));
            assert!(request.body.is_empty());
            assert_eq!(request.headers["x-aicode-account-track"], "consumer");
            assert_eq!(request.headers["user-agent"], user_agent);
            assert_eq!(request.headers["accept-encoding"], "gzip");
            for header in ["content-type", "x-goog-api-client", "x-goog-user-project"] {
                assert!(!request.headers.contains_key(header), "{header}");
            }
        }
    }
    *f.store.request_profile.lock().unwrap() =
        Some(crate::profile::object(json!({"client":"unsupported"})));
    assert!(f.quota.refresh(account.id()).await.is_err());
    assert!(
        f.catalog
            .account_models(account.id(), CatalogQuery::Refresh)
            .await
            .is_err()
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 16);
}

#[tokio::test]
async fn account_and_request_plans_use_the_first_official_license_name() {
    use crate::support::{context, request};
    use gateway_core::engine::provider::Provider as _;

    let server = MockServer::start().await;
    crate::support::projectless(&server).await;
    upstream(&server, json!(1.0), Duration::ZERO).await;
    let f = Fixture::new(&server.uri());
    let account = f.store.primary().loaded.lock().unwrap().account.clone();
    for (id, name) in [
        ("free-tier", "Antigravity Starter Quota"),
        ("g1-pro-tier", "Google AI Pro"),
        ("g1-ultra-tier", "Google AI Ultra"),
        ("future-tier", "New official plan"),
        ("future-tier", "Renamed official plan"),
    ] {
        Mock::given(path("/v1alpha:fetchLicenses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "licenses":[{"userTier":id,"tierDisplayName":name},
                            {"userTier":"ignored-tier","tierDisplayName":"Other license"}]
            })))
            .with_priority(1)
            .up_to_n_times(1)
            .mount(&server)
            .await;
        let expected = Some(name);
        f.quota.refresh(account.id()).await.unwrap();
        let view = f.quota.read(account.id()).await.unwrap();
        assert_eq!(view.plan_type.as_deref(), Some(id));
        assert_eq!(view.plan_type_display.as_deref(), expected);
        let stream = f
            .provider
            .clone()
            .execute(
                request(false),
                context(
                    crate::profile::Selection::default()
                        .resolve("2.34.0", None)
                        .frozen(),
                    CancellationToken::new(),
                ),
            )
            .await
            .unwrap();
        let snapshot = stream.metadata().account_snapshot().unwrap();
        assert_eq!(snapshot.plan_type_snapshot, view.plan_type);
        assert_eq!(snapshot.plan_type_display_snapshot.as_deref(), expected);
    }
}

#[tokio::test]
async fn informational_workspace_group_keeps_the_plan_without_inventing_windows() {
    let server = MockServer::start().await;
    crate::support::projectless(&server).await;
    let id = "ws-gemini-teams-standard-tier";
    Mock::given(path("/v1alpha:fetchLicenses"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "licenses":[{"userTier":id,"tierDisplayName":"Team Standard"}]
        })))
        .mount(&server)
        .await;
    Mock::given(path("/v1alpha:fetchQuotaStatus"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"quotaSummary": json!({
                "groups":[{"displayName":"Team","description":"Informational plan"}]
            })})),
        )
        .mount(&server)
        .await;
    Mock::given(path("/v1alpha:fetchConfig"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(crate::support::aicode_config(json!({"models":{}}))),
        )
        .mount(&server)
        .await;
    let f = Fixture::new(&server.uri());
    let account = f.store.primary().loaded.lock().unwrap().account.clone();
    f.quota.refresh(account.id()).await.unwrap();
    let view = f.quota.read(account.id()).await.unwrap();
    assert_eq!(view.plan_type.as_deref(), Some(id));
    assert_eq!(view.plan_type_display.as_deref(), Some("Team Standard"));
    assert!(view.windows.is_empty());
    assert!(!view.limit_reached);

    let bundle =
        provider_antigravity::initialize(f.store.ports(), std::env::temp_dir(), Default::default())
            .await
            .unwrap();
    assert_eq!(bundle.admin.plan_type_display(id), None);
    assert_eq!(
        bundle
            .admin
            .plan_type_display("ws-gemini-teams-future-tier"),
        None
    );
}

#[tokio::test]
async fn quota_refresh_projects_paid_plan_without_exhausting_other_models() {
    let server = MockServer::start().await;
    crate::support::projectless(&server).await;
    upstream(&server, json!(0.0), Duration::ZERO).await;
    let f = Fixture::new(&server.uri());
    let account = f.store.primary().loaded.lock().unwrap().account.clone();
    f.quota.refresh(account.id()).await.unwrap();
    let view = f.quota.read(account.id()).await.unwrap();
    assert_eq!(view.plan_type.as_deref(), Some("g1-pro-tier"));
    assert_eq!(view.windows.len(), 3);
    assert!(
        view.windows
            .iter()
            .all(|window| window.local_usage.is_none())
    );
    assert_eq!(view.windows[1].used_percent, Some(100.0));
    assert!(!view.limit_reached);
    assert_eq!(
        f.store
            .primary()
            .quota
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .state
            .access(),
        gateway_core::account::QuotaAccessState::Allowed
    );
    let gemini = f
        .quota
        .scheduling(std::slice::from_ref(&account), "fixture-model", None)
        .await
        .unwrap();
    let claude = f
        .quota
        .scheduling(std::slice::from_ref(&account), "other-model", None)
        .await
        .unwrap();
    assert!(gemini[account.id()].exhausted);
    assert!(!claude[account.id()].exhausted);
    assert_eq!(
        claude[account.id()]
            .signals
            .as_ref()
            .unwrap()
            .remaining_rank(),
        Some(8000)
    );
    {
        let mut old = f.store.primary().quota.lock().unwrap();
        old.as_mut().unwrap().observed_at = SystemTime::now() - Duration::from_secs(601);
    }
    let expired = f
        .quota
        .scheduling(std::slice::from_ref(&account), "fixture-model", None)
        .await
        .unwrap();
    assert!(!expired[account.id()].exhausted);
    assert!(expired[account.id()].signals.is_none());
}

#[tokio::test]
async fn protobuf_null_fraction_is_zero_in_returned_buckets() {
    let server = MockServer::start().await;
    crate::support::projectless(&server).await;
    upstream(&server, json!(null), Duration::ZERO).await;
    let f = Fixture::new(&server.uri());
    let account = f.store.primary().loaded.lock().unwrap().account.clone();
    let empty = f.quota.read(account.id()).await.unwrap();
    assert!(empty.windows.is_empty());
    f.quota.refresh(account.id()).await.unwrap();
    let view = f.quota.read(account.id()).await.unwrap();
    assert_eq!(view.windows[1].used_percent, Some(100.0));
    assert!(
        f.quota
            .scheduling(std::slice::from_ref(&account), "fixture-model", None)
            .await
            .unwrap()[account.id()]
        .exhausted
    );
}

#[tokio::test]
async fn failed_quota_observation_preserves_the_first_model_catalog() {
    for remaining in [json!(0.5), json!("invalid")] {
        let server = MockServer::start().await;
        crate::support::projectless(&server).await;
        upstream(&server, remaining.clone(), Duration::ZERO).await;
        if remaining.is_number() {
            Mock::given(path("/v1alpha:fetchQuotaStatus"))
                .respond_with(ResponseTemplate::new(500))
                .with_priority(1)
                .mount(&server)
                .await;
        }
        let f = Fixture::new(&server.uri());
        f.store
            .background_refresh
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let account = f.store.primary();
        *account.catalog.lock().unwrap() = None;
        let id = account.loaded.lock().unwrap().account.id().clone();
        f.catalog.account_changed(&id, true).await.unwrap();
        assert!(f.quota.refresh(&id).await.is_err());
        assert!(account.quota.lock().unwrap().is_none());
        assert!(
            !f.catalog
                .account_models(&id, CatalogQuery::Read)
                .await
                .unwrap()
                .models
                .is_empty()
        );
    }
}

#[tokio::test]
async fn failed_or_stale_refresh_preserves_persisted_quota() {
    let server = MockServer::start().await;
    crate::support::projectless(&server).await;
    upstream(&server, json!(0.5), Duration::ZERO).await;
    let f = Fixture::new(&server.uri());
    let account = f.store.primary().loaded.lock().unwrap().account.clone();
    f.quota.refresh(account.id()).await.unwrap();
    let first = f.store.primary().quota.lock().unwrap().clone().unwrap();
    server.reset().await;
    crate::support::projectless(&server).await;
    Mock::given(path("/v1alpha:fetchLicenses"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    assert!(f.quota.refresh(account.id()).await.is_err());
    assert_eq!(
        f.store.primary().quota.lock().unwrap().clone().unwrap(),
        first
    );
    // 退避到期后再验证实际在途请求的凭据版本隔离
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(31)).await;
    tokio::time::resume();
    server.reset().await;
    crate::support::projectless(&server).await;
    upstream(&server, json!(0.0), Duration::from_millis(150)).await;
    let service = f.quota.clone();
    let id = account.id().clone();
    let pending = tokio::spawn(async move { service.refresh(&id).await });
    for _ in 0..100 {
        if server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .any(|r| r.url.path() == "/v1alpha:fetchQuotaStatus")
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    f.store.primary().loaded.lock().unwrap().account = ProviderAccount::new(
        account.id().clone(),
        account.provider().clone(),
        "Fixture".into(),
        account.upstream_user_id().map(str::to_owned),
        "oauth".into(),
        CredentialRevision::new(2).unwrap(),
        account.access_token_expires_at(),
    )
    .with_account_facts(
        true,
        CredentialState::Ready,
        QuotaState::unknown(),
        None,
        None,
    );
    assert!(pending.await.unwrap().is_err());
    assert_eq!(
        f.store.primary().quota.lock().unwrap().clone().unwrap(),
        first
    );
    assert!(
        f.quota
            .read(account.id())
            .await
            .unwrap()
            .plan_type
            .is_none()
    );
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    f.quota.reconcile(&cancelled).await.unwrap();
    f.quota.reconcile(&CancellationToken::new()).await.unwrap();
    assert_eq!(
        f.quota
            .read(account.id())
            .await
            .unwrap()
            .plan_type
            .as_deref(),
        Some("g1-pro-tier")
    );
}

#[tokio::test]
async fn peer_model_facts_keep_membership_quota_and_revision_separate() {
    use gateway_core::{
        account::QuotaAccessState, engine::provider::Provider, error::ProviderErrorKind,
    };
    let server = MockServer::start().await;
    crate::support::projectless(&server).await;
    upstream(&server, json!(0.0), Duration::ZERO).await;
    let f = Fixture::new(&server.uri());
    let account = crate::support::account_record();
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
    let facts = f
        .quota
        .peer_model_facts(std::slice::from_ref(&account))
        .await
        .unwrap();
    let models = &facts[&account.id].models;
    assert_eq!(
        models["fixture-model"].unwrap().state.access(),
        QuotaAccessState::Exhausted
    );
    assert_eq!(
        models["other-model"].unwrap().state.access(),
        QuotaAccessState::Allowed
    );
    assert!(!models.contains_key("unavailable-model"));
    let result = f
        .provider
        .clone()
        .execute(
            crate::support::request(false),
            crate::support::context(
                crate::profile::Selection::default()
                    .resolve("2.34.0", None)
                    .frozen(),
                CancellationToken::new(),
            ),
        )
        .await;
    assert!(matches!(result, Err(e) if e.kind() == ProviderErrorKind::AccountPoolQuotaExhausted));
    f.store
        .primary()
        .quota
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .observed_at = SystemTime::now() - Duration::from_secs(601);
    let stale = f
        .quota
        .peer_model_facts(std::slice::from_ref(&account))
        .await
        .unwrap();
    assert!(stale[&account.id].models["fixture-model"].is_none());
    let mut relay = account.clone();
    relay.authentication_kind = "api_key".into();
    assert!(f.quota.peer_model_facts(&[relay]).await.unwrap().is_empty());
    let mut changed = account;
    changed.credential_revision = gateway_admin::model::Revision::new(2).unwrap();
    assert!(
        f.quota
            .peer_model_facts(&[changed])
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn exhausted_model_without_reset_releases_scheduling_and_peer_facts_at_five_minutes() {
    for other_reset in [None, Some(90), Some(1200)] {
        let server = MockServer::start().await;
        crate::support::projectless(&server).await;
        let f = Fixture::new(&server.uri());
        let account = f.store.primary().loaded.lock().unwrap().account.clone();
        let peer = crate::support::account_record();
        Mock::given(path("/v1alpha:fetchLicenses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"licenses":[{"userTier":"fixture-tier","tierDisplayName":"Fixture"}]}),
            ))
            .mount(&server)
            .await;
        let known = other_reset.map(|secs| SystemTime::now() + Duration::from_secs(secs));
        let models = json!({"models":{
            "fixture-model":{"displayName":"Gemini","modelProvider":"GOOGLE","quotaInfo":{"remainingFraction":0}},
            "other-model":{"displayName":"Claude","modelProvider":"ANTHROPIC","quotaInfo":{"remainingFraction":0,"resetTime":known.map(chrono::DateTime::<chrono::Utc>::from)}}
        }});
        Mock::given(path("/v1alpha:fetchQuotaStatus"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "quotaSummary":{"groups":[]},
                "buckets":[{"model":{"modelId":"fixture-model"},"remainingFraction":0},
                           {"model":{"modelId":"other-model"},"remainingFraction":0,"resetTime":known.map(chrono::DateTime::<chrono::Utc>::from)}]
            }))).mount(&server).await;
        Mock::given(path("/v1alpha:fetchConfig"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(crate::support::aicode_config(models)),
            )
            .mount(&server)
            .await;
        f.quota.refresh(account.id()).await.unwrap();
        let (state, observed) = {
            let q = f.store.primary().quota.lock().unwrap();
            let q = q.as_ref().unwrap();
            (q.state, q.observed_at)
        };
        let fallback = observed + Duration::from_secs(300);
        let deadline = known.map_or(fallback, |t| t.min(fallback));
        assert_eq!(state.reset_at(), known);
        assert_eq!(state.exhaustion_deadline(), Some(deadline));
        assert!(state.is_exhausted_at(deadline - Duration::from_nanos(1)));
        assert!(!state.is_exhausted_at(deadline));
        let facts = f
            .quota
            .peer_model_facts(std::slice::from_ref(&peer))
            .await
            .unwrap();
        let first = facts[&peer.id].models["fixture-model"].unwrap();
        assert_eq!(first.valid_until, fallback);
        assert_eq!(first.state.reset_at(), None);
        assert_eq!(first.state.exhaustion_deadline(), Some(fallback));
        let second = facts[&peer.id].models["other-model"].unwrap();
        assert_eq!(
            second.valid_until,
            known
                .unwrap_or(fallback)
                .min(observed + Duration::from_secs(600))
        );
        for (age, blocked) in [(299, true), (300, false)] {
            f.store
                .primary()
                .quota
                .lock()
                .unwrap()
                .as_mut()
                .unwrap()
                .observed_at = SystemTime::now() - Duration::from_secs(age);
            let schedule = f
                .quota
                .scheduling(std::slice::from_ref(&account), "fixture-model", None)
                .await
                .unwrap();
            assert_eq!(schedule[account.id()].exhausted, blocked);
            assert_eq!(schedule[account.id()].signals.is_some(), blocked);
            let peers = f
                .quota
                .peer_model_facts(std::slice::from_ref(&peer))
                .await
                .unwrap();
            assert_eq!(peers[&peer.id].models["fixture-model"].is_some(), blocked);
        }
    }
}

#[tokio::test]
async fn google_one_credits_require_opt_in_and_sufficient_balance() {
    use crate::support::{context, request};
    use futures::TryStreamExt;
    use gateway_core::engine::provider::Provider;
    for (balance, usable) in [("9", false), ("10", true)] {
        let server = MockServer::start().await;
        crate::support::projectless(&server).await;
        Mock::given(path("/v1alpha:fetchLicenses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "licenses":[{"userTier":"g1-pro-tier","tierDisplayName":"Google AI Pro"}]
            })))
            .mount(&server)
            .await;
        Mock::given(path("/v1alpha:fetchConfig")).respond_with(ResponseTemplate::new(200).set_body_json(crate::support::aicode_config(json!({
            "models":{"fixture-model":{"displayName":"Gemini","modelProvider":"GOOGLE","quotaInfo":{"remainingFraction":0}}}
        })))).mount(&server).await;
        Mock::given(path("/v1alpha:fetchQuotaStatus"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"quotaSummary":{"groups":[]},"buckets":[{"model":{"modelId":"fixture-model"},"remainingFraction":0}],"availableCredits":[{"creditType":"GOOGLE_ONE_AI","creditAmount":balance,"minimumUsableCreditAmount":"10"}]})))
            .mount(&server)
            .await;
        Mock::given(path("/v1alpha:generateContent"))
            .and(wiremock::matchers::body_partial_json(
                json!({"aicode":{"enabledCredits":["GOOGLE_ONE_AI"]}}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"candidates":[{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}]}),
            ))
            .expect(u64::from(usable))
            .mount(&server)
            .await;
        let fixture = Fixture::new(&server.uri());
        let primary = fixture.store.primary();
        for enabled in [false, true, false] {
            let account = {
                let mut loaded = primary.loaded.lock().unwrap();
                loaded.account = loaded.account.clone().with_auto_use_quota_credits(enabled);
                loaded.account.clone()
            };
            fixture.quota.refresh(account.id()).await.unwrap();
            {
                let q = primary.quota.lock().unwrap();
                let stored = q.as_ref().unwrap();
                assert_eq!(
                    stored.state.exhaustion_deadline(),
                    Some(stored.observed_at + Duration::from_secs(300))
                );
                assert_eq!(stored.state.reset_at(), None);
            }
            let credits = fixture
                .quota
                .read(account.id())
                .await
                .unwrap()
                .credits
                .unwrap();
            assert_eq!(credits.balance.as_deref(), Some(balance));
            assert_eq!(credits.has_credits, usable);
            let quota = fixture
                .quota
                .scheduling(std::slice::from_ref(&account), "fixture-model", None)
                .await
                .unwrap()
                .remove(account.id())
                .unwrap();
            assert_eq!(quota.exhausted, !(enabled && usable));
            let result = fixture
                .provider
                .clone()
                .execute(
                    request(false),
                    context(
                        crate::profile::Selection::default()
                            .resolve("2.34.0", None)
                            .frozen(),
                        CancellationToken::new(),
                    ),
                )
                .await;
            if enabled && usable {
                result.unwrap().try_collect::<Vec<_>>().await.unwrap();
            } else {
                assert!(result.is_err());
            }
        }
    }
}
