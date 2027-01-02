//! 验证通用额度桶延迟预热的时间边界、使用证据和重启去重

use super::*;
use gateway_core::account::{OpaqueProviderData, QuotaObservation, QuotaWarmupStateUpdate};

async fn setup() -> (
    Arc<MemoryAccountStore>,
    MockServer,
    chrono::DateTime<Utc>,
    i64,
) {
    setup_window(-300, 0).await
}

async fn setup_window(
    seconds_until_reset: i64,
    used: u64,
) -> (
    Arc<MemoryAccountStore>,
    MockServer,
    chrono::DateTime<Utc>,
    i64,
) {
    let now = Utc::now();
    let reset = now.timestamp() + seconds_until_reset;
    let observed_at = Utc
        .timestamp_opt(reset.min(now.timestamp()) - 60, 0)
        .unwrap();
    let (store, server) = setup_usage(usage(reset, used), observed_at).await;
    (store, server, now, reset)
}

async fn setup_usage(
    document: serde_json::Value,
    observed_at: chrono::DateTime<Utc>,
) -> (Arc<MemoryAccountStore>, MockServer) {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_bucket_warmup").await;
    store.set_quota_settings(
        "acct_bucket_warmup",
        serde_json::from_value(json!({
            "codex:604800s": {"warmup": {"model": "test-model"}}
        }))
        .unwrap(),
    );
    let account = store.account("acct_bucket_warmup").unwrap();
    let observed_at = SystemTime::from(observed_at);
    store
        .compare_and_swap_quota(QuotaObservation {
            merge_base: None,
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
    (store, MockServer::start().await)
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

fn custom_prompts_service(
    store: &Arc<MemoryAccountStore>,
    server: &MockServer,
) -> CodexCredentialQuotaService {
    let settings = OpaqueProviderData::new(
        json!({"warmupPrompts": ["2+3=?", "8-2=?"]})
            .as_object()
            .unwrap()
            .clone(),
    );
    CodexCredentialQuotaService::new(
        store.repository(),
        wire_profile(),
        reqwest::Client::builder().no_proxy().build().unwrap(),
        server.uri(),
        Arc::new(crate::support::MemoryCooldownPort::new()),
        Arc::new(crate::support::StaticRuntimePolicy(Some(settings))),
        Default::default(),
    )
}

async fn assert_custom_prompt(server: &MockServer) {
    let requests = server.received_requests().await.unwrap();
    let request = requests
        .iter()
        .find(|request| request.url.path() == "/codex/responses")
        .unwrap();
    let decoded = zstd::stream::decode_all(request.body.as_slice()).unwrap();
    let body: serde_json::Value = serde_json::from_slice(&decoded).unwrap();
    assert!(matches!(
        body["input"][0]["content"][0]["text"].as_str(),
        Some("2+3=?" | "8-2=?")
    ));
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
            .synchronize_passive_rate_limits(&account, &rate_limit_observations(&[observation]))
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
async fn second_precision_progress_waits_five_minutes_and_claim_survives_restart() {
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
    let account = store.account("acct_bucket_warmup").unwrap();
    let mut stored = store
        .load_quota_warmup_state(&account)
        .await
        .unwrap()
        .unwrap();
    // 整秒时间戳沿用同一预热边界与并发领取约束
    stored.data.get_mut("buckets").unwrap()["codex:604800s"]["reset_at"] = json!(reset);
    let observed_at = store
        .get_quotas(std::slice::from_ref(account.id()))
        .await
        .unwrap()[0]
        .observed_at;
    assert!(
        store
            .compare_and_swap_quota_warmup_state(QuotaWarmupStateUpdate {
                account: &account,
                expected_version: stored.version,
                expected_quota_observed_at: Some(observed_at),
                data: stored.data,
            })
            .await
            .unwrap()
    );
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
    let quota = custom_prompts_service(&store, &server);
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
    assert_custom_prompt(&server).await;
}

#[tokio::test]
async fn bucket_warmup_with_zero_percent_feedback_suppresses_cron_after_restart() {
    let (store, server, now, reset) = setup().await;
    let quota = custom_prompts_service(&store, &server);
    mount_usage(&server, reset + 604800, 0, 1).await;
    let event = json!({
        "type": "codex.rate_limits",
        "rate_limits": {
            "allowed": true,
            "primary": {"used_percent": 0, "window_minutes": 300, "reset_at": now.timestamp() + 18000},
            "secondary": {"used_percent": 0, "window_minutes": 10080, "reset_at": reset + 604800}
        }
    });
    let sse = format!(
        "event: codex.rate_limits\ndata: {event}\n\ndata: {{\"type\":\"response.completed\",\"response\":{{\"status\":\"completed\"}}}}\n\n"
    );
    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream"))
        .expect(1)
        .mount(&server)
        .await;
    assert_eq!(
        quota.execute_bucket_warmup_at(now).await.unwrap().warmed_up,
        1
    );
    assert_custom_prompt(&server).await;
    let restarted = service(&store, &server);
    let cron = restarted.execute_warmup("another-model").await.unwrap();
    assert_eq!((cron.warmed_up, cron.skipped_active), (0, 1));
}

#[tokio::test]
async fn bucket_warmup_stops_when_the_final_refresh_hits_another_window_limit() {
    let (store, server, now, reset) = setup().await;
    store.set_quota_settings(
        "acct_bucket_warmup",
        serde_json::from_value(json!({
            "codex:18000s": {"limitPercent": 90},
            "codex:604800s": {"warmup": {"model": "test-model"}}
        }))
        .unwrap(),
    );
    let mut refreshed = usage(reset + 604800, 0);
    refreshed["rate_limit"]["primary_window"] = json!({
        "used_percent": 90, "limit_window_seconds": 18000, "reset_at": now.timestamp() + 18000
    });
    Mock::given(method("GET"))
        .and(path("/api/codex/usage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(refreshed))
        .expect(1)
        .mount(&server)
        .await;
    mount_warmup(&server, 0).await;
    let quota = service(&store, &server);
    assert_eq!(
        quota.execute_bucket_warmup_at(now).await.unwrap().warmed_up,
        0
    );
    assert!(store.account("acct_bucket_warmup").unwrap().quota_paused());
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
            merge_base: None,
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

async fn mount_consume(server: &MockServer, code: &str, card: Option<&str>) {
    Mock::given(method("POST"))
        .and(path("/api/codex/rate-limit-reset-credits/consume"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "code": code,
            "credit": card.map(|id| json!({"id": id, "reset_type": "codex_rate_limits"}))
        })))
        .expect(1)
        .mount(server)
        .await;
}

#[tokio::test]
async fn rounded_request_in_idle_window_keeps_the_registered_boundary() {
    let (store, server, now, _) = setup_window(3 * 86400, 0).await;
    let quota = service(&store, &server);
    quota.execute_bucket_warmup_at(now).await.unwrap();
    observe_request(&quota, &store, now.timestamp() + 604800, false).await;
    assert_eq!(
        quota
            .execute_bucket_warmup_at(Utc::now() + chrono::Duration::minutes(5))
            .await
            .unwrap()
            .warmed_up,
        0
    );
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn rounded_request_in_the_natural_reset_second_skips_warmup() {
    let (store, server, now, reset) = setup().await;
    let quota = service(&store, &server);
    quota
        .execute_bucket_warmup_at(Utc.timestamp_opt(reset - 1, 0).unwrap())
        .await
        .unwrap();
    let account = store.account("acct_bucket_warmup").unwrap();
    let mut document = usage(reset + 604800, 0);
    document["_cpr_bucket_last_used_at"] = json!({"codex": reset});
    let observed_at = SystemTime::from(Utc.timestamp_opt(reset, 500_000_000).unwrap());
    store
        .compare_and_swap_quota(QuotaObservation {
            account_id: account.id().clone(),
            expected_revision: account.revision(),
            quota: OpaqueProviderData::new(document.as_object().unwrap().clone()),
            observed_at,
            state: QuotaState::allowed(observed_at),
            merge_base: None,
            quota_pause: None,
            expected_connection: None,
            plan_type: None,
        })
        .await
        .unwrap();
    assert_eq!(
        quota.execute_bucket_warmup_at(now).await.unwrap().warmed_up,
        0
    );
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn confirmed_credit_retries_the_quota_check_after_restart() {
    let (store, server, now, _) = setup_window(3 * 86400, 90).await;
    let quota = service(&store, &server);
    quota.execute_bucket_warmup_at(now).await.unwrap();
    let account = store.account("acct_bucket_warmup").unwrap();
    let key = uuid::Uuid::new_v4();
    mount_consume(&server, "reset", None).await;
    quota
        .consume_reset_credit(account.id(), Some("credit_1"), key)
        .await
        .unwrap();
    let confirmed = Utc::now();
    quota
        .execute_bucket_warmup_at(confirmed + chrono::Duration::minutes(4))
        .await
        .unwrap();
    assert_eq!(server.received_requests().await.unwrap().len(), 1);

    server.reset().await;
    let outage = Mock::given(method("GET"))
        .and(path("/api/codex/usage"))
        .respond_with(ResponseTemplate::new(400))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let first = quota
        .execute_bucket_warmup_at(confirmed + chrono::Duration::minutes(5))
        .await
        .unwrap();
    assert_eq!(first.failed, 1);
    drop(outage);
    let restarted = service(&store, &server);
    mount_usage(&server, now.timestamp() + 604800, 0, 1).await;
    mount_warmup(&server, 1).await;
    assert_eq!(
        restarted
            .execute_bucket_warmup_at(confirmed + chrono::Duration::minutes(9))
            .await
            .unwrap()
            .warmed_up,
        0
    );
    assert_eq!(
        restarted
            .execute_bucket_warmup_at(confirmed + chrono::Duration::minutes(10))
            .await
            .unwrap()
            .warmed_up,
        1
    );
}

#[tokio::test]
async fn latest_credit_retries_keep_the_claim_and_new_credits_can_warm_up() {
    let (store, server, now, _) = setup_window(3 * 86400, 90).await;
    let account = store.account("acct_bucket_warmup").unwrap();
    let first_key = uuid::Uuid::new_v4();
    for (code, key, requested_card, returned_card, expected) in [
        ("reset", first_key, None, Some("first"), 1),
        ("already_redeemed", first_key, None, None, 0),
        (
            "already_redeemed",
            uuid::Uuid::new_v4(),
            Some("first"),
            None,
            0,
        ),
        ("reset", uuid::Uuid::new_v4(), None, None, 1),
        ("reset", uuid::Uuid::new_v4(), None, None, 1),
    ] {
        let quota = service(&store, &server);
        mount_consume(&server, code, returned_card).await;
        mount_usage(&server, now.timestamp() + 604800, 0, expected).await;
        mount_warmup(&server, expected).await;
        quota
            .consume_reset_credit(account.id(), requested_card, key)
            .await
            .unwrap();
        let summary = quota
            .execute_bucket_warmup_at(Utc::now() + chrono::Duration::minutes(5))
            .await
            .unwrap();
        assert_eq!(summary.warmed_up, expected);
        server.verify().await;
        server.reset().await;
    }
}

#[tokio::test]
async fn rounded_request_after_credit_consume_skips_warmup() {
    let (store, server, now, _) = setup_window(3 * 86400, 90).await;
    let quota = service(&store, &server);
    let account = store.account("acct_bucket_warmup").unwrap();
    mount_consume(&server, "reset", None).await;
    quota
        .consume_reset_credit(account.id(), None, uuid::Uuid::new_v4())
        .await
        .unwrap();
    observe_request(&quota, &store, now.timestamp() + 604800, false).await;
    assert_eq!(
        quota
            .execute_bucket_warmup_at(Utc::now() + chrono::Duration::minutes(5))
            .await
            .unwrap()
            .warmed_up,
        0
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn reset_credit_consume_skips_warmup_when_new_cycle_already_has_usage() {
    let (store, server, now, _) = setup_window(3 * 86400, 80).await;
    let quota = service(&store, &server);
    assert_eq!(
        quota.execute_bucket_warmup_at(now).await.unwrap().warmed_up,
        0
    );
    let account = store.account("acct_bucket_warmup").unwrap();
    quota
        .prepare_scheduling(std::slice::from_ref(&account))
        .await;
    mount_consume(&server, "reset", None).await;
    mount_usage(&server, now.timestamp() + 7 * 24 * 60 * 60, 1, 1).await;
    mount_warmup(&server, 0).await;
    quota
        .consume_reset_credit(account.id(), None, uuid::Uuid::new_v4())
        .await
        .unwrap();
    assert_eq!(
        quota
            .scheduling_signals(&account)
            .unwrap()
            .shift_usage()
            .map(|usage| usage.used_percent),
        Some(0)
    );
    assert_eq!(
        quota
            .execute_bucket_warmup_at(Utc::now() + chrono::Duration::minutes(5))
            .await
            .unwrap()
            .warmed_up,
        0
    );
    assert_eq!(
        quota
            .scheduling_signals(&account)
            .unwrap()
            .shift_usage()
            .map(|usage| usage.used_percent),
        Some(1)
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
    mount_consume(&server, "already_redeemed", None).await;
    mount_usage(&server, Utc::now().timestamp() + 7 * 24 * 60 * 60, 0, 1).await;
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
async fn idle_probe_requires_a_used_long_general_window_with_its_own_warmup() {
    let now = Utc::now();
    let reset = now.timestamp() + 7200;
    let warmup = json!({"warmup": {"model": "test-model"}});
    for (seconds, used, expected) in [
        (18_000, 80, 0),
        (18_001, 80, 1),
        (86_400, 0, 0),
        (2_592_000, 25, 1),
    ] {
        let mut document = usage(reset, 90);
        document["rate_limit"]["primary_window"] = json!({
            "limit_window_seconds": seconds, "used_percent": used, "reset_at": reset,
        });
        let (store, server) = setup_usage(document, now - chrono::Duration::hours(1)).await;
        store.set_quota_settings(
            "acct_bucket_warmup",
            serde_json::from_value(json!({
                (format!("codex:{seconds}s")): warmup,
                "codex:604800s": {"limitPercent": 99},
            }))
            .unwrap(),
        );
        mount_usage(&server, reset, 90, expected).await;
        service(&store, &server)
            .execute_bucket_warmup_at(now)
            .await
            .unwrap();
        assert_eq!(
            server.received_requests().await.unwrap().len() as u64,
            expected,
            "{seconds}s"
        );
    }
}

#[tokio::test]
async fn idle_weekly_probe_leaves_the_short_window_reset_to_quota_sync() {
    let now = Utc::now();
    let reset = now.timestamp() + 3 * 86400;
    let mut document = usage(reset, 90);
    document["rate_limit"]["primary_window"] = json!({
        "limit_window_seconds": 18000, "used_percent": 10, "reset_at": now.timestamp(),
    });
    let (store, server) = setup_usage(document, now - chrono::Duration::hours(1)).await;
    let quota = service(&store, &server);
    let due = Utc.timestamp_opt(now.timestamp() + 120, 0).unwrap();
    let before = due - chrono::Duration::seconds(1);
    quota.execute_bucket_warmup_at(before).await.unwrap();
    quota.synchronize_at(before.into()).await.unwrap();
    assert!(server.received_requests().await.unwrap().is_empty());

    mount_usage(&server, reset, 90, 1).await;
    quota.execute_bucket_warmup_at(due).await.unwrap();
    assert_eq!(quota.synchronize_at(due.into()).await.unwrap().updated, 1);
}

#[tokio::test]
async fn long_windows_share_a_probe_and_keep_the_retry_delay_after_restart() {
    // 让跨一小时的两次复查都落在测试凭据有效期内
    let now = Utc::now() - chrono::Duration::minutes(10);
    let reset = now.timestamp() + 3 * 86400;
    let mut document = usage(reset, 90);
    document["rate_limit"]["primary_window"] = json!({
        "limit_window_seconds": 86400, "used_percent": 25, "reset_at": now.timestamp() + 7200,
    });
    let (store, server) = setup_usage(document, now - chrono::Duration::hours(1)).await;
    store.set_quota_settings(
        "acct_bucket_warmup",
        serde_json::from_value(json!({
            "codex:86400s": {"warmup": {"model": "test-model"}},
            "codex:604800s": {"warmup": {"model": "test-model"}},
        }))
        .unwrap(),
    );
    let quota = service(&store, &server);
    let account = store.account("acct_bucket_warmup").unwrap();
    quota
        .apply_rate_limit_429(&account, Some(Duration::from_secs(60)), now.into())
        .await
        .unwrap();
    quota.execute_bucket_warmup_at(now).await.unwrap();
    assert!(server.received_requests().await.unwrap().is_empty());

    let outage = Mock::given(method("GET"))
        .and(path("/api/codex/usage"))
        .respond_with(ResponseTemplate::new(400))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let first = now + chrono::Duration::minutes(1);
    assert_eq!(
        quota.execute_bucket_warmup_at(first).await.unwrap().failed,
        1
    );
    drop(outage);
    let restarted = service(&store, &server);
    let next = first + chrono::Duration::hours(1);
    restarted
        .execute_bucket_warmup_at(next - chrono::Duration::seconds(1))
        .await
        .unwrap();
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    mount_usage(&server, reset, 90, 1).await;
    restarted.execute_bucket_warmup_at(next).await.unwrap();
}

#[tokio::test]
async fn idle_weekly_window_finds_early_reset_and_warms_once_after_restart() {
    let now = Utc::now();
    let reset = now.timestamp() + 3 * 86400;
    let observed = now - chrono::Duration::hours(1);
    let (store, server) =
        setup_usage(usage(reset, 70), observed - chrono::Duration::minutes(1)).await;
    let quota = service(&store, &server);
    let account = store.account("acct_bucket_warmup").unwrap();
    // 真实额度反馈推迟下次查询，随后单独更新套餐不影响通用额度的复查时间
    let headers = [
        ("x-codex-secondary-used-percent".to_owned(), "90".to_owned()),
        (
            "x-codex-secondary-window-minutes".to_owned(),
            "10080".to_owned(),
        ),
        ("x-codex-secondary-reset-at".to_owned(), reset.to_string()),
    ];
    quota
        .synchronize_passive_rate_limits(
            &account,
            &crate::support::quota_header_observations(&headers, observed.into()),
        )
        .await
        .unwrap();
    quota
        .execute_bucket_warmup_at(now - chrono::Duration::seconds(1))
        .await
        .unwrap();
    assert!(server.received_requests().await.unwrap().is_empty());

    quota
        .synchronize_passive_rate_limits(
            &account,
            &crate::support::quota_header_observations(
                &[("x-codex-plan-type".to_owned(), "plus".to_owned())],
                (now - chrono::Duration::seconds(1)).into(),
            ),
        )
        .await
        .unwrap();
    assert_eq!(
        store.account("acct_bucket_warmup").unwrap().plan_type(),
        Some("plus")
    );
    mount_usage(&server, reset, 0, 1).await;
    let other = service(&store, &server);
    let (one, two) = tokio::join!(
        quota.execute_bucket_warmup_at(now),
        other.execute_bucket_warmup_at(now)
    );
    assert_eq!(one.unwrap().warmed_up + two.unwrap().warmed_up, 0);
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    let boundary = chrono::DateTime::<Utc>::from(
        store
            .get_quotas(std::slice::from_ref(account.id()))
            .await
            .unwrap()[0]
            .observed_at,
    );
    assert!(boundary >= now);
    server.reset().await;
    assert_eq!(
        quota
            .execute_bucket_warmup_at(boundary + chrono::Duration::seconds(299))
            .await
            .unwrap()
            .warmed_up,
        0
    );
    assert!(server.received_requests().await.unwrap().is_empty());
    mount_usage(&server, reset + 604800, 0, 1).await;
    mount_warmup(&server, 1).await;
    assert_eq!(
        service(&store, &server)
            .execute_bucket_warmup_at(boundary + chrono::Duration::minutes(5))
            .await
            .unwrap()
            .warmed_up,
        1
    );
    assert_eq!(
        service(&store, &server)
            .execute_bucket_warmup_at(boundary + chrono::Duration::minutes(10))
            .await
            .unwrap()
            .warmed_up,
        0
    );
}

#[tokio::test]
async fn early_reset_distinguishes_usage_within_the_same_second() {
    for used_after_reset in [false, true] {
        let (store, server, now, reset) = setup_window(3 * 86400, 90).await;
        let quota = service(&store, &server);
        quota.execute_bucket_warmup_at(now).await.unwrap();
        let second = now.timestamp() - 2;
        let detected = Utc.timestamp_opt(second, 900_000_000).unwrap();
        let before = Utc.timestamp_opt(second, 100_000_000).unwrap();
        let account = store.account("acct_bucket_warmup").unwrap();
        let mut document = usage(reset, 0);
        document["_cpr_bucket_last_used_at"] = json!({"codex": before});
        let observe = |document: serde_json::Value, observed: chrono::DateTime<Utc>| {
            let account = account.clone();
            let store = store.clone();
            async move {
                let observed_at = SystemTime::from(observed);
                store
                    .compare_and_swap_quota(QuotaObservation {
                        account_id: account.id().clone(),
                        expected_revision: account.revision(),
                        quota: OpaqueProviderData::new(document.as_object().unwrap().clone()),
                        observed_at,
                        state: QuotaState::allowed(observed_at),
                        merge_base: None,
                        quota_pause: None,
                        expected_connection: None,
                        plan_type: None,
                    })
                    .await
                    .unwrap();
            }
        };
        observe(document.clone(), detected).await;
        quota.execute_bucket_warmup_at(detected).await.unwrap();
        if used_after_reset {
            let after = Utc.timestamp_opt(second, 950_000_000).unwrap();
            document["_cpr_bucket_last_used_at"] = json!({"codex": after});
            observe(document, after).await;
        }
        let restarted = service(&store, &server);
        let due = detected + chrono::Duration::minutes(5);
        assert_eq!(
            restarted
                .execute_bucket_warmup_at(due - chrono::Duration::milliseconds(1))
                .await
                .unwrap()
                .warmed_up,
            0
        );
        assert!(server.received_requests().await.unwrap().is_empty());
        let expected = u64::from(!used_after_reset);
        mount_usage(&server, reset + 604800, 0, expected).await;
        mount_warmup(&server, expected).await;
        assert_eq!(
            restarted
                .execute_bucket_warmup_at(due)
                .await
                .unwrap()
                .warmed_up,
            expected,
            "used_after_reset={used_after_reset}"
        );
    }
}
