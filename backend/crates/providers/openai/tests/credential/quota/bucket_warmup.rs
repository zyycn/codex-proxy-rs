//! 验证通用额度桶延迟预热的时间边界、使用证据和重启去重

use super::*;
use gateway_core::account::{OpaqueProviderData, QuotaObservation};

async fn setup() -> (
    Arc<MemoryAccountStore>,
    MockServer,
    chrono::DateTime<Utc>,
    i64,
) {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_bucket_warmup").await;
    store.set_quota_settings(
        "acct_bucket_warmup",
        serde_json::from_value(json!({
            "codex:604800s": {"warmup": {"model": "test-model"}}
        }))
        .unwrap(),
    );
    let now = Utc::now();
    let reset = now.timestamp() - 300;
    let account = store.account("acct_bucket_warmup").unwrap();
    let observed_at = SystemTime::from(Utc.timestamp_opt(reset - 60, 0).unwrap());
    store
        .compare_and_swap_quota(QuotaObservation {
            quota_pause: None,
            expected_connection: None,
            plan_type: None,
            account_id: account.id().clone(),
            expected_revision: account.revision(),
            quota: OpaqueProviderData::new(usage(reset, 0).as_object().unwrap().clone()),
            observed_at,
            state: QuotaState::allowed(observed_at),
        })
        .await
        .unwrap();
    (store, MockServer::start().await, now, reset)
}

fn usage(reset: i64, used: u64) -> serde_json::Value {
    json!({"rate_limit": {"allowed": true, "secondary_window": {
        "used_percent": used, "limit_window_seconds": 604800, "reset_at": reset,
    }}})
}

fn service(store: &Arc<MemoryAccountStore>, server: &MockServer) -> CodexCredentialQuotaService {
    quota_service_with_base_url(
        store,
        reqwest::Client::builder().no_proxy().build().unwrap(),
        server.uri(),
    )
}

async fn observe_request(
    service: &CodexCredentialQuotaService,
    store: &MemoryAccountStore,
    reset: i64,
    named: bool,
) {
    let account = store.account("acct_bucket_warmup").unwrap();
    let window = json!({"used_percent": 0, "window_minutes": 10080, "reset_at": reset});
    let event = if named {
        json!({"type":"codex.rate_limits", "rate_limits": {"primary": window},
            "additional_rate_limits": {"Other feature": {"primary": window}}})
    } else {
        json!({"type":"codex.rate_limits", "rate_limits": {"secondary": window}})
    };
    let observation = parse_rate_limits_event(&event).unwrap();
    assert!(
        service
            .synchronize_passive_rate_limits(&account, &[observation])
            .await
            .unwrap()
    );
}

async fn mount_usage(server: &MockServer, reset: i64, used: u64, expected: u64) {
    Mock::given(method("GET"))
        .and(path("/api/codex/usage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(usage(reset, used)))
        .expect(expected)
        .mount(server)
        .await;
}

async fn mount_usage_any(server: &MockServer, reset: i64, used: u64) {
    Mock::given(method("GET"))
        .and(path("/api/codex/usage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(usage(reset, used)))
        .mount(server)
        .await;
}

async fn mount_warmup(server: &MockServer, expected: u64) {
    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n",
            "text/event-stream",
        ))
        .expect(expected)
        .mount(server)
        .await;
}

#[tokio::test]
async fn waits_five_minutes_and_claim_survives_service_restart() {
    let (store, server, now, reset) = setup().await;
    let quota = service(&store, &server);
    mount_usage(&server, reset + 604800, 0, 1).await;
    mount_warmup(&server, 1).await;
    let before = Utc.timestamp_opt(reset + 299, 0).unwrap();
    assert_eq!(
        quota
            .execute_bucket_warmup_at(before)
            .await
            .unwrap()
            .warmed_up,
        0
    );
    assert!(server.received_requests().await.unwrap().is_empty());
    let (one, two) = tokio::join!(
        quota.execute_bucket_warmup_at(now),
        quota.execute_bucket_warmup_at(now)
    );
    assert_eq!(one.unwrap().warmed_up + two.unwrap().warmed_up, 1);
    let restarted = service(&store, &server);
    assert_eq!(
        restarted
            .execute_bucket_warmup_at(now + chrono::Duration::minutes(10))
            .await
            .unwrap()
            .warmed_up,
        0
    );
}

#[tokio::test]
async fn zero_percent_request_skips_cycle_and_survives_usage_refresh() {
    let (store, server, now, reset) = setup().await;
    let quota = service(&store, &server);
    quota
        .execute_bucket_warmup_at(Utc.timestamp_opt(reset - 1, 0).unwrap())
        .await
        .unwrap();
    observe_request(&quota, &store, reset + 604800, false).await;
    mount_usage(&server, reset + 604800, 0, 1).await;
    mount_warmup(&server, 0).await;
    quota
        .refresh_account(&store.account("acct_bucket_warmup").unwrap().id().clone())
        .await
        .unwrap();
    assert_eq!(
        quota
            .execute_bucket_warmup_at(now + chrono::Duration::minutes(10))
            .await
            .unwrap()
            .warmed_up,
        0
    );
    assert_eq!(
        service(&store, &server)
            .execute_bucket_warmup_at(now + chrono::Duration::hours(1))
            .await
            .unwrap()
            .warmed_up,
        0
    );
}

#[tokio::test]
async fn named_bucket_request_does_not_skip_general_bucket() {
    let (store, server, now, reset) = setup().await;
    let quota = service(&store, &server);
    quota
        .execute_bucket_warmup_at(Utc.timestamp_opt(reset - 1, 0).unwrap())
        .await
        .unwrap();
    observe_request(&quota, &store, reset + 604800, true).await;
    mount_usage(&server, reset + 604800, 0, 1).await;
    mount_warmup(&server, 1).await;
    assert_eq!(
        quota.execute_bucket_warmup_at(now).await.unwrap().warmed_up,
        1
    );
}

#[tokio::test]
async fn final_usage_refresh_skips_external_usage_in_new_cycle() {
    let (store, server, now, reset) = setup().await;
    let quota = service(&store, &server);
    quota
        .execute_bucket_warmup_at(Utc.timestamp_opt(reset - 1, 0).unwrap())
        .await
        .unwrap();
    mount_usage(&server, reset + 604800, 1, 1).await;
    mount_warmup(&server, 0).await;
    assert_eq!(
        quota.execute_bucket_warmup_at(now).await.unwrap().warmed_up,
        0
    );
}

#[tokio::test]
async fn cron_warmup_counts_as_usage_without_percentage_change() {
    let (store, server, now, reset) = setup().await;
    let quota = service(&store, &server);
    quota
        .execute_bucket_warmup_at(Utc.timestamp_opt(reset - 1, 0).unwrap())
        .await
        .unwrap();
    mount_warmup(&server, 1).await;
    assert_eq!(
        quota
            .execute_warmup("another-model")
            .await
            .unwrap()
            .warmed_up,
        1
    );
    assert_eq!(
        quota.execute_bucket_warmup_at(now).await.unwrap().warmed_up,
        0
    );
}

#[tokio::test]
async fn pre_reset_usage_and_arbitrary_general_window_still_warm_up() {
    let (store, server, now, reset) = setup().await;
    store.set_quota_settings(
        "acct_bucket_warmup",
        serde_json::from_value(json!({
            "codex:86400s": {"warmup": {"model": "test-model"}}
        }))
        .unwrap(),
    );
    let account = store.account("acct_bucket_warmup").unwrap();
    let mut document = usage(reset, 0);
    document["rate_limit"]["secondary_window"]["limit_window_seconds"] = json!(86400);
    document["_cpr_bucket_last_used_at"] = json!({"codex": reset - 1});
    let observed_at = SystemTime::from(Utc.timestamp_opt(reset - 1, 0).unwrap());
    store
        .compare_and_swap_quota(QuotaObservation {
            quota_pause: None,
            expected_connection: None,
            plan_type: None,
            account_id: account.id().clone(),
            expected_revision: account.revision(),
            quota: OpaqueProviderData::new(document.as_object().unwrap().clone()),
            observed_at,
            state: QuotaState::allowed(observed_at),
        })
        .await
        .unwrap();
    let quota = service(&store, &server);
    quota
        .execute_bucket_warmup_at(Utc.timestamp_opt(reset - 1, 0).unwrap())
        .await
        .unwrap();
    document["rate_limit"]["secondary_window"]["reset_at"] = json!(reset + 86400);
    document
        .as_object_mut()
        .unwrap()
        .remove("_cpr_bucket_last_used_at");
    Mock::given(method("GET"))
        .and(path("/api/codex/usage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(document))
        .expect(1)
        .mount(&server)
        .await;
    mount_warmup(&server, 1).await;
    assert_eq!(
        quota.execute_bucket_warmup_at(now).await.unwrap().warmed_up,
        1
    );
}

async fn setup_future_reset(
    used: u64,
    last_used: bool,
) -> (
    Arc<MemoryAccountStore>,
    MockServer,
    chrono::DateTime<Utc>,
    i64,
) {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_bucket_warmup").await;
    store.set_quota_settings(
        "acct_bucket_warmup",
        serde_json::from_value(json!({
            "codex:604800s": {"warmup": {"model": "test-model"}}
        }))
        .unwrap(),
    );
    let now = Utc::now();
    let reset = now.timestamp() + 3 * 24 * 60 * 60;
    let account = store.account("acct_bucket_warmup").unwrap();
    let mut document = usage(reset, used);
    if last_used {
        document["_cpr_bucket_last_used_at"] = json!({"codex": now.timestamp() - 60});
    }
    let observed_at = SystemTime::from(now - chrono::Duration::seconds(30));
    store
        .compare_and_swap_quota(QuotaObservation {
            quota_pause: None,
            expected_connection: None,
            plan_type: None,
            account_id: account.id().clone(),
            expected_revision: account.revision(),
            quota: OpaqueProviderData::new(document.as_object().unwrap().clone()),
            observed_at,
            state: QuotaState::allowed(observed_at),
        })
        .await
        .unwrap();
    (store, MockServer::start().await, now, reset)
}

async fn observe_early_reset(
    store: &MemoryAccountStore,
    now: chrono::DateTime<Utc>,
    keep_last_used: bool,
) {
    let account = store.account("acct_bucket_warmup").unwrap();
    let new_reset = now.timestamp() + 7 * 24 * 60 * 60;
    let mut document = usage(new_reset, 0);
    if keep_last_used {
        document["_cpr_bucket_last_used_at"] = json!({"codex": now.timestamp() - 60});
    }
    let observed_at = SystemTime::from(now);
    store
        .compare_and_swap_quota(QuotaObservation {
            quota_pause: None,
            expected_connection: None,
            plan_type: None,
            account_id: account.id().clone(),
            expected_revision: account.revision(),
            quota: OpaqueProviderData::new(document.as_object().unwrap().clone()),
            observed_at,
            state: QuotaState::allowed(observed_at),
        })
        .await
        .unwrap();
}

async fn mount_consume(server: &MockServer, code: &str) {
    Mock::given(method("POST"))
        .and(path("/api/codex/rate-limit-reset-credits/consume"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "code": code,
            "credit": {"id": "credit_1", "reset_type": "codex_rate_limits"}
        })))
        .expect(1)
        .mount(server)
        .await;
}

#[tokio::test]
async fn early_reset_pulls_registered_boundary_back_and_becomes_due() {
    let (store, server, now, _) = setup_future_reset(80, true).await;
    let quota = service(&store, &server);
    assert_eq!(
        quota.execute_bucket_warmup_at(now).await.unwrap().warmed_up,
        0
    );
    observe_early_reset(&store, now, true).await;
    mount_usage(&server, now.timestamp() + 7 * 24 * 60 * 60, 0, 1).await;
    mount_warmup(&server, 1).await;
    assert_eq!(
        quota
            .execute_bucket_warmup_at(now + chrono::Duration::minutes(4))
            .await
            .unwrap()
            .warmed_up,
        0
    );
    assert_eq!(
        quota
            .execute_bucket_warmup_at(now + chrono::Duration::minutes(5))
            .await
            .unwrap()
            .warmed_up,
        1
    );
}

#[tokio::test]
async fn idle_rolling_reset_does_not_pull_registered_boundary_back() {
    let (store, server, now, reset) = setup_future_reset(0, false).await;
    let quota = service(&store, &server);
    assert_eq!(
        quota.execute_bucket_warmup_at(now).await.unwrap().warmed_up,
        0
    );
    observe_early_reset(&store, now, false).await;
    mount_usage(&server, now.timestamp() + 7 * 24 * 60 * 60, 0, 1).await;
    mount_warmup(&server, 1).await;
    assert_eq!(
        quota
            .execute_bucket_warmup_at(now + chrono::Duration::minutes(5))
            .await
            .unwrap()
            .warmed_up,
        0
    );
    assert_eq!(
        quota
            .execute_bucket_warmup_at(Utc.timestamp_opt(reset + 300, 0).unwrap())
            .await
            .unwrap()
            .warmed_up,
        1
    );
}

#[tokio::test]
async fn reset_credit_consume_starts_warmup_when_config_is_enabled() {
    let (store, server, now, _) = setup_future_reset(80, true).await;
    let quota = service(&store, &server);
    assert_eq!(
        quota.execute_bucket_warmup_at(now).await.unwrap().warmed_up,
        0
    );
    mount_consume(&server, "reset").await;
    mount_usage(&server, now.timestamp() + 7 * 24 * 60 * 60, 0, 2).await;
    mount_warmup(&server, 1).await;
    quota
        .consume_reset_credit(
            &store.account("acct_bucket_warmup").unwrap().id().clone(),
            None,
            uuid::Uuid::new_v4(),
        )
        .await
        .unwrap();
    assert_eq!(
        quota
            .execute_bucket_warmup_at(Utc::now())
            .await
            .unwrap()
            .warmed_up,
        0
    );
    assert_eq!(
        quota
            .execute_bucket_warmup_at(Utc::now() + chrono::Duration::minutes(5))
            .await
            .unwrap()
            .warmed_up,
        1
    );
}

#[tokio::test]
async fn already_redeemed_reset_credit_also_starts_enabled_warmup() {
    let (store, server, now, _) = setup_future_reset(80, true).await;
    let quota = service(&store, &server);
    assert_eq!(
        quota.execute_bucket_warmup_at(now).await.unwrap().warmed_up,
        0
    );
    mount_consume(&server, "already_redeemed").await;
    mount_usage(&server, now.timestamp() + 7 * 24 * 60 * 60, 0, 2).await;
    mount_warmup(&server, 1).await;
    quota
        .consume_reset_credit(
            &store.account("acct_bucket_warmup").unwrap().id().clone(),
            None,
            uuid::Uuid::new_v4(),
        )
        .await
        .unwrap();
    assert_eq!(
        quota
            .execute_bucket_warmup_at(Utc::now() + chrono::Duration::minutes(5))
            .await
            .unwrap()
            .warmed_up,
        1
    );
}

#[tokio::test]
async fn reset_credit_consume_skips_warmup_when_new_cycle_already_has_usage() {
    let (store, server, now, _) = setup_future_reset(80, true).await;
    let quota = service(&store, &server);
    assert_eq!(
        quota.execute_bucket_warmup_at(now).await.unwrap().warmed_up,
        0
    );
    mount_consume(&server, "reset").await;
    mount_usage(&server, now.timestamp() + 7 * 24 * 60 * 60, 1, 1).await;
    mount_warmup(&server, 0).await;
    quota
        .consume_reset_credit(
            &store.account("acct_bucket_warmup").unwrap().id().clone(),
            None,
            uuid::Uuid::new_v4(),
        )
        .await
        .unwrap();
    assert_eq!(
        quota
            .execute_bucket_warmup_at(Utc::now() + chrono::Duration::minutes(5))
            .await
            .unwrap()
            .warmed_up,
        0
    );
}

#[tokio::test]
async fn reset_credit_consume_starts_warmup_after_previous_cycle_was_completed() {
    let (store, server, _, reset) = setup().await;
    let quota = service(&store, &server);
    // 先登记并完成本轮（窗口已到期且已有使用证据时跳过预热），再消费重置卡开启新窗口
    quota
        .execute_bucket_warmup_at(Utc.timestamp_opt(reset - 1, 0).unwrap())
        .await
        .unwrap();
    observe_request(&quota, &store, reset + 604800, false).await;
    mount_consume(&server, "reset").await;
    mount_usage_any(&server, Utc::now().timestamp() + 7 * 24 * 60 * 60, 0).await;
    mount_warmup(&server, 1).await;
    quota
        .consume_reset_credit(
            &store.account("acct_bucket_warmup").unwrap().id().clone(),
            None,
            uuid::Uuid::new_v4(),
        )
        .await
        .unwrap();
    assert_eq!(
        quota
            .execute_bucket_warmup_at(Utc::now())
            .await
            .unwrap()
            .warmed_up,
        0
    );
    assert_eq!(
        quota
            .execute_bucket_warmup_at(Utc::now() + chrono::Duration::minutes(5))
            .await
            .unwrap()
            .warmed_up,
        1
    );
}
