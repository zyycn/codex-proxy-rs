//! 持久化额度的有效期与短暂并发占用共同参与选号

use std::collections::BTreeSet;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gateway_core::account::{
    AccountCandidate, AccountConcurrencyLimit, AccountEligibilityPolicy, AccountRuntimeSignals,
    AccountSelectionContext, AccountSelectionPolicy, AccountSelector, AccountWeight,
    OpaqueProviderData, ProviderAccount, ProviderAccountStore as _, QuotaAccessState,
    QuotaEvidence, QuotaObservation, QuotaState, RotationStrategy,
};
use gateway_core::time::DeploymentTimeZone;
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::{MemoryAccountStore, create_account, quota_service};

async fn persist_snapshot(
    store: &Arc<MemoryAccountStore>,
    id: &str,
    observed_at: SystemTime,
    rate_limit: Value,
) -> ProviderAccount {
    persist_document(store, id, observed_at, json!({"rate_limit":rate_limit})).await
}

async fn persist_document(
    store: &Arc<MemoryAccountStore>,
    id: &str,
    observed_at: SystemTime,
    document: Value,
) -> ProviderAccount {
    create_account(store, id).await;
    let account = store.account(id).expect("created account");
    store
        .compare_and_swap_quota(QuotaObservation {
            merge_base: None,
            quota_pause: None,
            expected_connection: None,
            plan_type: None,
            account_id: account.id().clone(),
            expected_revision: account.revision(),
            quota: OpaqueProviderData::new(document.as_object().expect("quota object").clone()),
            observed_at,
            state: QuotaState::allowed(observed_at),
        })
        .await
        .expect("persist quota");
    store.account(id).expect("persisted account")
}

fn timestamp(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH).expect("epoch").as_secs()
}

#[tokio::test]
async fn only_account_wide_weekly_quota_supplies_shift_threshold() {
    let store = Arc::new(MemoryAccountStore::default());
    let now = SystemTime::now();
    let future = timestamp(now + Duration::from_secs(3600));
    for (id, seconds, reset, expected) in [
        ("acct_weekly", 604_800, future, Some(0)),
        ("acct_short", 18_000, future, None),
        ("acct_daily", 86_400, future, None),
        ("acct_monthly", 2_592_000, future, None),
        ("acct_expired", 604_800, timestamp(now) - 60, None),
    ] {
        let account = persist_snapshot(
            &store,
            id,
            now,
            json!({
                "allowed": true, "primary_window": {
                    "used_percent": 79.9, "limit_window_seconds": seconds, "reset_at": reset
                }
            }),
        )
        .await;
        let service = quota_service(&store);
        service
            .prepare_scheduling(std::slice::from_ref(&account))
            .await;
        let percent = service
            .scheduling_signals(&account)
            .and_then(|signals| signals.shift_usage().map(|usage| usage.used_percent));
        assert_eq!(percent, expected, "{id}");
    }
}

#[tokio::test]
async fn weekly_share_survives_restart_and_streams_across_midnight() {
    let store = Arc::new(MemoryAccountStore::default());
    let id = "acct_weekly_share";
    let midnight = DeploymentTimeZone::default()
        .day_start(chrono::Utc::now())
        .unwrap();
    let reset = (midnight + chrono::Duration::days(4)).timestamp();
    // 升级前只有原始周额度，昨天最后一条读数来自同一条跨日流
    let account = persist_snapshot(
        &store,
        id,
        (midnight - chrono::Duration::hours(1)).into(),
        json!({"secondary_window": {
            "used_percent": 0, "limit_window_seconds": 604_800, "reset_at": reset
        }}),
    )
    .await;
    let observations = [(-1, 25), (0, 35)]
        .into_iter()
        .flat_map(|(second, used)| {
            let headers = [
                ("x-codex-active-limit".into(), "codex".into()),
                ("x-codex-secondary-window-minutes".into(), "10080".into()),
                ("x-codex-secondary-used-percent".into(), used.to_string()),
                ("x-codex-secondary-reset-at".into(), reset.to_string()),
            ];
            crate::support::quota_header_observations(
                &headers,
                (midnight + chrono::Duration::seconds(second)).into(),
            )
        })
        .collect::<Vec<_>>();
    quota_service(&store)
        .synchronize_passive_rate_limits(&account, &observations)
        .await
        .unwrap();
    let server = MockServer::start().await;
    Mock::given(method("GET")).and(path("/api/codex/usage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "rate_limit":{"secondary_window":{"used_percent":50,"limit_window_seconds":604800,"reset_at":reset}}
        }))).mount(&server).await;
    let restarted = super::quota_service_with_base_url(
        &store,
        reqwest::Client::builder().no_proxy().build().unwrap(),
        server.uri(),
    );
    restarted
        .prepare_scheduling(std::slice::from_ref(&account))
        .await;
    let signals = restarted.scheduling_signals(&account).unwrap();
    assert_eq!(signals.shift_usage().unwrap().used_percent, 10);
    assert_eq!(signals.remaining_rank(), Some(6500));
    store.set_quota_settings(
        id,
        serde_json::from_value(json!({"codex:604800s":{"limitPercent":45}})).unwrap(),
    );
    restarted.refresh_account(account.id()).await.unwrap();
    let account = store.account(id).unwrap();
    assert!(account.quota_paused());
    let service = quota_service(&store);
    service.read_account(account.id()).await.unwrap();
    let signals = service.scheduling_signals(&account).unwrap();
    assert_eq!(signals.shift_usage().unwrap().used_percent, 25);
    assert_eq!(signals.remaining_rank(), Some(5000));
}

#[tokio::test]
async fn late_weekly_feedback_after_an_early_reset_keeps_the_new_window_and_daily_share() {
    use gateway_core::account::duty::{AccountSchedules, DailyShift, ScheduleDuty, SchedulePolicy};
    use gateway_core::routing::RuntimeAccount;
    use provider_openai::transport::CodexRateLimitObservation;

    let store = Arc::new(MemoryAccountStore::default());
    let id = "acct_early_weekly_reset";
    let start = DeploymentTimeZone::default()
        .day_start(chrono::Utc::now())
        .unwrap()
        - chrono::Duration::hours(12);
    let at = |seconds| SystemTime::from(start + chrono::Duration::seconds(seconds));
    let new = start.timestamp() + 604_800;
    let old = new - 25 * 3600;
    let account = persist_snapshot(
        &store,
        id,
        at(-180),
        json!({"primary_window": {
            "used_percent": 29, "limit_window_seconds": 604800, "reset_at": old
        }}),
    )
    .await;
    let reading = |seconds, used, reset| CodexRateLimitObservation {
        observed_at: at(seconds),
        rate_limits: super::parse_rate_limits_event(&json!({
            "type": "codex.rate_limits",
            "rate_limits": {"primary": {
                "used_percent": used, "window_minutes": 10080, "reset_at": reset
            }}
        }))
        .unwrap(),
    };
    let service = quota_service(&store);
    // 旧连接取到旧快照后才遇到并发提交，重试时须重新核对周期
    let late = [reading(35, 30, old)];
    let (read, commit) = store.hold_next_quota_read();
    let mut pending = std::pin::pin!(service.synchronize_passive_rate_limits(&account, &late));
    tokio::select! {
        result = &mut pending => panic!("feedback finished before reset: {result:?}"),
        ready = read => ready.unwrap(),
    }
    service
        .synchronize_passive_rate_limits(
            &account,
            &[
                reading(-60, 30, old),
                reading(0, 0, new),
                reading(30, 30, old),
            ],
        )
        .await
        .unwrap();

    commit.send(()).unwrap();
    assert!(!pending.await.unwrap());
    let restarted = quota_service(&store);
    let saved = restarted.read_account(account.id()).await.unwrap().unwrap();
    assert_eq!(saved.windows()[0].reset_at().unwrap().timestamp(), new);
    assert_eq!(saved.windows()[0].used_percent(), Some(0.0));
    restarted
        .synchronize_passive_rate_limits(
            &account,
            &[reading(40, 0, new), reading(2100, 1, new - 6)],
        )
        .await
        .unwrap();
    let usage = restarted
        .scheduling_signals(&account)
        .unwrap()
        .shift_usage()
        .unwrap();
    assert_eq!(usage.used_percent, 2);
    let schedules = AccountSchedules {
        accounts: [(
            id.to_owned(),
            vec![DailyShift {
                id: "all".into(),
                start: 0,
                end: 0,
            }],
        )]
        .into(),
        policy: SchedulePolicy {
            early_finish: true,
            limit_percent: 30,
            ..Default::default()
        },
        ..Default::default()
    };
    let runtime = RuntimeAccount::new(account.provider().clone(), BTreeSet::new());
    assert_eq!(
        schedules.duty(account.id(), &runtime, at(2100), Some(usage)),
        Some(ScheduleDuty::OnDuty)
    );
}

#[tokio::test]
async fn weekly_progress_restarts_without_a_saved_reset_and_survives_partial_feedback() {
    let store = Arc::new(MemoryAccountStore::default());
    let id = "acct_partial_week";
    let now: SystemTime = (DeploymentTimeZone::default()
        .day_start(chrono::Utc::now())
        .unwrap()
        - chrono::Duration::hours(12))
    .into();
    let reset = timestamp(now) + 6 * 86_400;
    // 没有周期字段的进度不能参与排班，账号本身的额度仍然有效
    let observed_at = now - Duration::from_secs(60);
    let account = persist_document(
        &store,
        id,
        observed_at,
        json!({
            "rate_limit":{"secondary_window": {
                "used_percent": 1, "limit_window_seconds": 604800, "reset_at": reset
            }},
            "_cpr_weekly_progress":{"codex:604800s":{
                "used_percent": 1.0, "daily_percent": 32.0,
                "observed_at":chrono::DateTime::<chrono::Utc>::from(observed_at)
            }}
        }),
    )
    .await;
    let headers = |age, pairs: &[(&str, &str)]| {
        crate::support::quota_header_observations(
            &pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<Vec<_>>(),
            now - Duration::from_secs(age),
        )
    };
    let current = reset.to_string();
    let old = (reset - 86_400).to_string();
    let weekly = |age, used: &str, end: &str| {
        headers(
            age,
            &[
                ("x-codex-primary-window-minutes", "10080"),
                ("x-codex-primary-used-percent", used),
                ("x-codex-primary-reset-at", end),
            ],
        )
    };
    let service = quota_service(&store);
    let saved = service.read_account(account.id()).await.unwrap().unwrap();
    assert_eq!(saved.windows()[0].used_percent(), Some(1.0));
    assert_eq!(
        service.scheduling_signals(&account).unwrap().shift_usage(),
        None
    );
    assert!(
        !service
            .synchronize_passive_rate_limits(&account, &weekly(40, "30", &old))
            .await
            .unwrap()
    );
    service
        .synchronize_passive_rate_limits(&account, &weekly(30, "3", &current))
        .await
        .unwrap();
    assert_eq!(
        service
            .scheduling_signals(&account)
            .unwrap()
            .shift_usage()
            .unwrap()
            .used_percent,
        0
    );
    let partial = headers(
        20,
        &[
            ("x-codex-primary-window-minutes", "300"),
            ("x-codex-primary-used-percent", "7"),
        ],
    );
    quota_service(&store)
        .synchronize_passive_rate_limits(&account, &partial)
        .await
        .unwrap();
    let mixed = headers(
        10,
        &[
            ("x-codex-primary-window-minutes", "10080"),
            ("x-codex-primary-used-percent", "100"),
            ("x-codex-primary-reset-at", &old),
            ("x-codex-limit-reached", "true"),
            ("x-codex-bengalfox-primary-window-minutes", "10080"),
            ("x-codex-bengalfox-primary-used-percent", "12"),
            ("x-codex-bengalfox-primary-reset-at", &old),
        ],
    );
    let restarted = quota_service(&store);
    restarted
        .synchronize_passive_rate_limits(&account, &mixed)
        .await
        .unwrap();
    let saved = restarted.read_account(account.id()).await.unwrap().unwrap();
    assert!(!saved.quota().is_exhausted());
    let windows: Vec<_> = saved
        .windows()
        .iter()
        .map(|w| (w.key(), w.used_percent()))
        .collect();
    assert_eq!(
        windows,
        [
            ("codex:18000s", Some(7.0)),
            ("codex_bengalfox:604800s", Some(12.0))
        ]
    );
    restarted
        .synchronize_passive_rate_limits(&account, &weekly(0, "5", &current))
        .await
        .unwrap();
    let usage = restarted
        .scheduling_signals(&account)
        .unwrap()
        .shift_usage()
        .unwrap();
    assert_eq!(usage.used_percent, 2);
}

#[tokio::test]
async fn expired_weekly_reading_retains_daily_progress_but_drops_ranking() {
    let store = Arc::new(MemoryAccountStore::default());
    let now = SystemTime::now();
    let reset = timestamp(now) - 60;
    let account = persist_snapshot(
        &store,
        "acct_weekly_reset",
        now - Duration::from_secs(7200),
        json!({"secondary_window": {
            "used_percent": 65, "limit_window_seconds": 604_800, "reset_at": reset
        }}),
    )
    .await;
    let headers = [
        ("x-codex-active-limit".into(), "codex".into()),
        ("x-codex-secondary-window-minutes".into(), "10080".into()),
        ("x-codex-secondary-used-percent".into(), "90".into()),
        ("x-codex-secondary-reset-at".into(), reset.to_string()),
    ];
    quota_service(&store)
        .synchronize_passive_rate_limits(
            &account,
            &crate::support::quota_header_observations(&headers, now - Duration::from_secs(3600)),
        )
        .await
        .unwrap();
    let service = quota_service(&store);
    service
        .prepare_scheduling(std::slice::from_ref(&account))
        .await;
    let signals = service.scheduling_signals(&account).unwrap();
    assert_eq!(signals.shift_usage().unwrap().used_percent, 25);
    assert_eq!((signals.reset_at(), signals.remaining_rank()), (None, None));
}

#[tokio::test]
async fn old_weekly_quota_should_outweigh_one_in_flight_title_request() {
    let store = Arc::new(MemoryAccountStore::default());
    let now = SystemTime::now();
    let reset_at = timestamp(now + Duration::from_secs(6 * 3600));
    let mut accounts = Vec::new();
    for (id, used_percent, age_minutes) in [("acct_74", 74, 41), ("acct_96", 96, 16)] {
        accounts.push(
            persist_snapshot(
                &store,
                id,
                now - Duration::from_secs(age_minutes * 60),
                json!({
                    "allowed": true,
                    "primary_window": {
                        "used_percent": used_percent,
                        "reset_at": reset_at,
                        "limit_window_seconds": 604_800
                    }
                }),
            )
            .await
            .with_scheduling(
                Some(AccountConcurrencyLimit::new(10).expect("concurrency")),
                AccountWeight::DEFAULT,
            ),
        );
    }
    let service = quota_service(&store);
    service.prepare_scheduling(&accounts).await;
    let candidates = accounts
        .into_iter()
        .map(|account| AccountCandidate {
            inherited_concurrency: None,
            planned_weekly_reset: None,
            signals: AccountRuntimeSignals {
                in_flight: u32::from(account.id().as_str() == "acct_74"),
                recent_requests: 0,
                last_started_at: None,
                quota_reset_at: None,
                shift_usage: None,
                quota_reset_windows: None,
                quota_remaining_rank: None,
                cooldown: None,
                failure_rate_basis_points: None,
                first_output_latency_ms: None,
            }
            .with_provider_quota(service.scheduling_signals(&account)),
            account,
        })
        .collect::<Vec<_>>();
    for cursor in 0..20 {
        let context = AccountSelectionContext {
            policy: AccountSelectionPolicy::new(
                RotationStrategy::Smart,
                NonZeroU32::new(3).expect("default concurrency"),
            ),
            now,
            excluded_accounts: BTreeSet::new(),
            busy_accounts: Default::default(),
            deferred_until: Default::default(),
            preferred_account: None,
            bound_session_account: None,
            preferred_account_overrides_weight: true,
            round_robin_cursor: cursor,
            eligibility: AccountEligibilityPolicy::Enforce,
            account_scope: None,
            reserved_concurrency: 0,
        };
        let selected = AccountSelector
            .select(&candidates, &context)
            .expect("available account");
        assert_eq!(selected.candidate().account.id().as_str(), "acct_74");
    }
}

#[tokio::test]
async fn old_quota_should_drop_reset_short_window_and_keep_weekly_window() {
    let store = Arc::new(MemoryAccountStore::default());
    let now = SystemTime::now();
    let weekly_reset = now + Duration::from_secs(6 * 3600);
    let account = persist_snapshot(
        &store,
        "acct_mixed_resets",
        now - Duration::from_secs(41 * 60),
        json!({
            "primary_window": {
                "used_percent": 99,
                "reset_at": timestamp(now - Duration::from_secs(60)),
                "limit_window_seconds": 18_000
            },
            "secondary_window": {
                "used_percent": 74,
                "reset_at": timestamp(weekly_reset),
                "limit_window_seconds": 604_800
            }
        }),
    )
    .await;
    let service = quota_service(&store);
    service
        .read_account(account.id())
        .await
        .expect("read quota");
    let signals = service.scheduling_signals(&account).expect("weekly quota");
    assert_eq!(
        signals.shift_usage().map(|usage| usage.used_percent),
        Some(0)
    );
    assert_eq!(
        (signals.remaining_rank(), signals.reset_at().map(timestamp)),
        (Some(2600), Some(timestamp(weekly_reset)))
    );
}

#[tokio::test]
async fn undated_quota_should_expire_independently_of_dated_weekly_quota() {
    for (age_minutes, minutes, expected_remaining, expected_share) in [
        (1, None, 100, 14),
        (41, None, 2600, 14),
        (1, Some(300), 100, 14),
        (1, Some(10080), 100, 29),
        (41, Some(10080), 2600, 14),
    ] {
        let store = Arc::new(MemoryAccountStore::default());
        let id = "acct_undated_window";
        create_account(&store, id).await;
        let account = store.account(id).unwrap();
        let now = SystemTime::now();
        let at = now - Duration::from_secs(age_minutes * 60);
        let reset = timestamp(now + Duration::from_secs(6 * 3600));
        let quota = quota_service(&store);
        for (observed_at, primary, secondary) in
            [(at - Duration::from_secs(1), 70, 60), (at, 99, 74)]
        {
            let mut headers = vec![
                ("x-codex-primary-used-percent".into(), primary.to_string()),
                (
                    "x-codex-secondary-used-percent".into(),
                    secondary.to_string(),
                ),
                ("x-codex-secondary-window-minutes".into(), "10080".into()),
                ("x-codex-secondary-reset-at".into(), reset.to_string()),
            ];
            if let Some(minutes) = minutes {
                headers.push(("x-codex-primary-window-minutes".into(), minutes.to_string()));
            }
            quota
                .synchronize_passive_rate_limits(
                    &account,
                    &crate::support::quota_header_observations(&headers, observed_at),
                )
                .await
                .unwrap();
        }
        let service = quota_service(&store);
        service
            .prepare_scheduling(std::slice::from_ref(&account))
            .await;
        let signals = service.scheduling_signals(&account).unwrap();
        assert_eq!(
            (
                signals.remaining_rank(),
                signals.shift_usage().map(|usage| usage.used_percent)
            ),
            (Some(expected_remaining), Some(expected_share)),
            "observation age: {age_minutes} minutes, primary minutes: {minutes:?}"
        );
    }
}

#[tokio::test]
async fn old_undated_quota_should_remain_unknown_after_cache_hydration() {
    let store = Arc::new(MemoryAccountStore::default());
    let account = persist_snapshot(
        &store,
        "acct_undated_only",
        SystemTime::now() - Duration::from_secs(41 * 60),
        json!({"primary_window": {"used_percent": 74}}),
    )
    .await;
    let service = quota_service(&store);
    for _ in 0..2 {
        service
            .prepare_scheduling(std::slice::from_ref(&account))
            .await;
        assert_eq!(service.scheduling_signals(&account), None);
    }
    assert_eq!(store.quota_reads(), 1);
}

#[tokio::test]
async fn fresh_reset_observation_should_clear_previous_scheduling_signals() {
    let store = Arc::new(MemoryAccountStore::default());
    let now = SystemTime::now();
    let account = persist_snapshot(
        &store,
        "acct_fresh_reset",
        now,
        json!({"primary_window": {
            "used_percent": 74,
            "reset_at": timestamp(now + Duration::from_secs(3600))
        }}),
    )
    .await;
    let service = quota_service(&store);
    service
        .prepare_scheduling(std::slice::from_ref(&account))
        .await;
    assert_eq!(
        service
            .scheduling_signals(&account)
            .and_then(|s| s.remaining_rank()),
        Some(2600)
    );

    let headers = vec![
        ("x-codex-active-limit".to_owned(), "codex".to_owned()),
        ("x-codex-primary-used-percent".to_owned(), "74".to_owned()),
        (
            "x-codex-primary-reset-at".to_owned(),
            timestamp(now - Duration::from_secs(60)).to_string(),
        ),
    ];
    assert!(
        service
            .synchronize_passive_rate_limits(
                &account,
                &crate::support::quota_header_observations(&headers, SystemTime::now())
            )
            .await
            .expect("reset observation")
    );
    assert_eq!(service.scheduling_signals(&account), None);
}

#[tokio::test]
async fn reset_window_should_not_clear_confirmed_exhaustion() {
    let store = Arc::new(MemoryAccountStore::default());
    let now = SystemTime::now();
    let reset_at = now - Duration::from_secs(60);
    let account = persist_snapshot(
        &store,
        "acct_exhausted_reset",
        now - Duration::from_secs(41 * 60),
        json!({"primary_window": {"used_percent": 100, "reset_at": timestamp(reset_at)}}),
    )
    .await;
    super::persist_quota_state(
        &store,
        &account,
        QuotaState::exhausted(QuotaEvidence::ProviderDenied, now, Some(reset_at)),
    )
    .await;
    let service = quota_service(&store);
    service
        .prepare_scheduling(std::slice::from_ref(&account))
        .await;
    assert_eq!(service.scheduling_signals(&account), None);
    assert_eq!(
        store
            .account("acct_exhausted_reset")
            .expect("account")
            .quota()
            .access(),
        QuotaAccessState::Exhausted
    );
}

#[tokio::test]
async fn weekly_window_prefers_the_first_weekly_reset_independently_of_short_resets() {
    let store = Arc::new(MemoryAccountStore::default());
    let now = UNIX_EPOCH + Duration::from_secs(timestamp(SystemTime::now()));
    let mut accounts = Vec::new();
    // 三个账号的短窗口与周窗口顺序相反，确保选择的是配置的窗口而非最早时间
    for (id, hour, day) in [("acct_one", 1, 2), ("acct_two", 2, 3), ("acct_three", 3, 1)] {
        accounts.push(persist_snapshot(&store, id, now, json!({
            "primary_window": {"used_percent":10,"limit_window_seconds":18000,"reset_at":timestamp(now) + hour * 3600u64},
            "secondary_window": {"used_percent":10,"limit_window_seconds":604800,"reset_at":timestamp(now) + day * 86400u64}
        })).await);
    }
    let service = quota_service(&store);
    service.prepare_scheduling(&accounts).await;
    let candidates = accounts
        .into_iter()
        .map(|account| AccountCandidate {
            inherited_concurrency: None,
            planned_weekly_reset: None,
            signals: AccountRuntimeSignals {
                in_flight: 0,
                recent_requests: 0,
                last_started_at: None,
                quota_reset_at: None,
                shift_usage: None,
                quota_reset_windows: None,
                quota_remaining_rank: None,
                cooldown: None,
                failure_rate_basis_points: None,
                first_output_latency_ms: None,
            }
            .with_provider_quota(service.scheduling_signals(&account)),
            account,
        })
        .collect::<Vec<_>>();
    let mut config = json!({"loadWeight":0,"quotaWeight":0,"healthWeight":0,"latencyWeight":0,"resetWeight":1,"queueWeight":0});
    let policy = |strategy, config: &Value| {
        AccountSelectionPolicy::new(strategy, NonZeroU32::new(3).unwrap())
            .with_smart_scheduling(serde_json::from_value(config.clone()).unwrap())
    };
    let mut context = AccountSelectionContext {
        policy: policy(RotationStrategy::Smart, &config),
        now,
        excluded_accounts: Default::default(),
        busy_accounts: Default::default(),
        deferred_until: Default::default(),
        preferred_account: None,
        bound_session_account: None,
        preferred_account_overrides_weight: false,
        round_robin_cursor: 0,
        eligibility: AccountEligibilityPolicy::Enforce,
        account_scope: None,
        reserved_concurrency: 0,
    };
    let selected = |pool: &[AccountCandidate], context: &AccountSelectionContext| {
        AccountSelector
            .select(pool, context)
            .unwrap()
            .candidate()
            .account
            .id()
            .as_str()
            .to_owned()
    };
    config["resetWindowWeights"] = json!({"fiveHour":1,"weekly":0,"monthly":0});
    context.policy = policy(RotationStrategy::Smart, &config);
    assert_eq!(selected(&candidates, &context), "acct_one");
    config["resetWindowWeights"] = json!({"fiveHour":0,"weekly":1,"monthly":0});
    context.policy = policy(RotationStrategy::Smart, &config);
    assert_eq!(selected(&candidates, &context), "acct_three");
    let trace = gateway_core::diagnostics::TraceContext::new("req_weekly");
    trace.account_selection(&candidates, &context, None);
    let snapshot = trace.snapshot().unwrap();
    let data = &snapshot["events"][0]["data"];
    for (candidate, expected) in
        data["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .zip([1.0 / 3.0, 0.25, 0.5])
    {
        assert!((candidate["smartScore"].as_f64().unwrap() - expected).abs() < 1e-10);
    }
    assert!(1.0 / 3.0 - 0.25 > data["smartScoreTolerance"].as_f64().unwrap());
    context.round_robin_cursor = 1;
    assert_eq!(selected(&candidates[..2], &context), "acct_one");
    context.policy = policy(RotationStrategy::QuotaResetPriority, &config);
    assert_eq!(selected(&candidates, &context), "acct_one");
}
