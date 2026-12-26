//! 验证智能调度权重、软亲和与容量约束的组合行为

use gateway_core::account::{
    AccountQuotaResetWindow, AccountSelector, PreferredAccountSelection, QuotaResetPeriod,
    RotationStrategy, SmartSchedulingConfig,
};
use serde_json::json;
use std::time::{Duration, Instant, SystemTime};

use futures::FutureExt;
use gateway_core::concurrency::{
    CapacityWait, ConcurrencyQueuePolicy, ConcurrencyWaitBudget, ConcurrencyWaitQueue,
};

use super::{candidate_with_concurrency, context, weighted_candidate};

#[test]
fn reserved_pool_scoring_and_trace_use_its_capacity_instead_of_the_normal_limit() {
    let mut context = context(RotationStrategy::Smart);
    context.reserved_concurrency = 5;
    context.policy = context
        .policy
        .with_smart_scheduling(SmartSchedulingConfig::new([1.0, 0.0, 0.0, 0.0, 0.0, 0.0]).unwrap());
    let candidates = [
        candidate_with_concurrency("acct_large_normal", 2, 100),
        candidate_with_concurrency("acct_small_normal", 1, 1),
    ];
    let selection = AccountSelector.select(&candidates, &context).unwrap();
    assert_eq!(
        selection.candidate().account.id().as_str(),
        "acct_small_normal"
    );
    let trace = gateway_core::diagnostics::TraceContext::new("req_reserved_scores");
    trace.account_selection(&candidates, &context, Some(&selection));
    let snapshot = trace.snapshot().unwrap();
    let selected = &snapshot["events"][0]["data"]["candidates"][0];
    assert_eq!(selected["concurrencyLimit"], 5);
    assert_eq!(selected["inFlight"], 1);
    assert_eq!(selected["recentRequests"], 0);
    assert_eq!(selected["smartScore"], 0.8);
}

#[test]
fn smart_config_rejects_invalid_weights_and_incomplete_wire_values() {
    for value in [-0.1, 10.1, 0.01, f64::NAN, f64::INFINITY] {
        for dimension in 0..6 {
            let mut weights = [1.0; 6];
            weights[dimension] = value;
            assert!(SmartSchedulingConfig::new(weights).is_err());
        }
    }
    assert!(SmartSchedulingConfig::new([0.0; 6]).is_err());
    for value in [json!({}), json!(null), json!({"loadWeight": 1.0})] {
        assert!(serde_json::from_value::<SmartSchedulingConfig>(value).is_err());
    }
    let config = SmartSchedulingConfig::new([0.0, 0.1, 9.9, 10.0, 1.2, 2.3]).unwrap();
    let encoded = serde_json::to_value(config).unwrap();
    assert_eq!(
        serde_json::from_value::<SmartSchedulingConfig>(encoded).unwrap(),
        config
    );
}

#[test]
fn reset_weight_rewards_only_future_resets_and_preserves_capacity_checks() {
    let mut context = context(RotationStrategy::Smart);
    context.policy = context.policy.with_smart_scheduling(serde_json::from_value(json!({
        "loadWeight":0, "quotaWeight":0, "healthWeight":0, "latencyWeight":0, "resetWeight":1, "queueWeight":0,
        "resetWindowWeights":{"fiveHour":0,"weekly":1,"monthly":0}
    })).unwrap());
    let mut candidates = [
        candidate_with_concurrency("acct_unknown", 0, 2),
        candidate_with_concurrency("acct_past", 0, 2),
        candidate_with_concurrency("acct_now", 0, 2),
        candidate_with_concurrency("acct_near", 0, 2),
        candidate_with_concurrency("acct_far", 0, 2),
    ];
    for (candidate, reset_at) in candidates[1..].iter_mut().zip([
        context.now - Duration::from_secs(1),
        context.now,
        context.now + Duration::from_secs(3600),
        context.now + Duration::from_secs(86_400),
    ]) {
        candidate.signals.quota_reset_windows = Some(
            [AccountQuotaResetWindow {
                remaining_rank: None,
                period: QuotaResetPeriod::Weekly,
                reset_at,
            }]
            .into(),
        );
    }
    assert_eq!(
        AccountSelector
            .select(&candidates, &context)
            .unwrap()
            .candidate()
            .account
            .id()
            .as_str(),
        "acct_near"
    );
    let trace = gateway_core::diagnostics::TraceContext::new("req_reset_scores");
    trace.account_selection(&candidates, &context, None);
    let snapshot = trace.snapshot().unwrap();
    let scores = snapshot["events"][0]["data"]["candidates"]
        .as_array()
        .unwrap();
    for (candidate, expected) in scores.iter().zip([0.0, 0.0, 0.0, 0.96, 0.5]) {
        assert!((candidate["smartScore"].as_f64().unwrap() - expected).abs() < 1e-10);
    }
    candidates[3].signals.in_flight = 2;
    assert_eq!(
        AccountSelector
            .select(&candidates, &context)
            .unwrap()
            .candidate()
            .account
            .id()
            .as_str(),
        "acct_far"
    );
    candidates[3].signals.in_flight = 0;
    context.now += Duration::from_secs(3600);
    assert_eq!(
        AccountSelector
            .select(&candidates, &context)
            .unwrap()
            .candidate()
            .account
            .id()
            .as_str(),
        "acct_far"
    );
}

#[test]
fn zero_or_absent_window_weights_disable_reset_scores_and_tolerance() {
    let mut context = context(RotationStrategy::Smart);
    let mut candidate = candidate_with_concurrency("acct_reset", 0, 2);
    candidate.signals.quota_reset_windows = Some(
        [AccountQuotaResetWindow {
            remaining_rank: None,
            period: QuotaResetPeriod::Monthly,
            reset_at: context.now + Duration::from_secs(1),
        }]
        .into(),
    );
    let omitted = json!({"loadWeight":0,"quotaWeight":0,"healthWeight":0,"latencyWeight":0,"resetWeight":10,"queueWeight":0});
    let mut disabled = omitted.clone();
    disabled["resetWindowWeights"] = json!({"fiveHour":0,"weekly":0,"monthly":0});
    for wire in [omitted, disabled] {
        let config: SmartSchedulingConfig = serde_json::from_value(wire).unwrap();
        context.policy = context.policy.with_smart_scheduling(config);
        let trace = gateway_core::diagnostics::TraceContext::new("req_zero_windows");
        trace.account_selection(std::slice::from_ref(&candidate), &context, None);
        let events = trace.snapshot().unwrap();
        let data = &events["events"][0]["data"];
        assert_eq!(data["candidates"][0]["smartScore"], 0.0);
        assert_eq!(data["smartScoreTolerance"], 0.0);
        assert_eq!(
            serde_json::to_value(config).unwrap()["resetWindowWeights"],
            json!({"fiveHour":0.0,"weekly":0.0,"monthly":0.0})
        );
    }
}

#[test]
fn queue_weight_balances_live_pressure_and_health_only_when_enabled_for_smart() {
    for (strategy, queue_weight, expects_shortest) in [
        (RotationStrategy::Smart, 0.0, true),
        (RotationStrategy::Smart, 0.2, false),
        (RotationStrategy::Smart, 2.0, true),
        (RotationStrategy::RoundRobin, 0.2, true),
        (RotationStrategy::QuotaResetPriority, 0.2, true),
        (RotationStrategy::Sticky, 0.2, true),
    ] {
        let mut candidates = [
            candidate_with_concurrency("acct_healthy", 2, 2),
            candidate_with_concurrency("acct_shortest", 2, 2),
        ];
        candidates[1].signals.failure_rate_basis_points = Some(6000);
        let mut context = context(strategy);
        context.policy = context.policy.with_smart_scheduling(
            SmartSchedulingConfig::new([0.0, 0.0, 1.0, 0.0, 0.0, queue_weight]).unwrap(),
        );
        let queue = ConcurrencyWaitQueue::default();
        let head = queue
            .enqueue(
                &[candidates[0].account.id().clone()],
                2,
                Instant::now() + Duration::from_secs(2),
            )
            .unwrap();
        let budget = ConcurrencyWaitBudget::default();
        let policy = ConcurrencyQueuePolicy {
            max_waiting: 2,
            timeout: Duration::from_secs(2),
        };
        let mut waiting = CapacityWait::new(
            &queue,
            policy,
            SystemTime::now() + Duration::from_secs(2),
            &budget,
        );
        let keys = AccountSelector.wait_candidates(&candidates, &context);
        assert!(
            AccountSelector
                .wait_for_capacity(&mut waiting, &keys, &candidates, &context)
                .now_or_never()
                .is_none()
        );
        assert_eq!(
            queue.has_waiters(candidates[1].account.id()),
            expects_shortest,
            "{strategy:?}, {queue_weight}"
        );
        // 新请求不能绕过已经选定的队列，取消请求同步归还位置
        let newcomer = CapacityWait::new(
            &queue,
            policy,
            SystemTime::now() + Duration::from_secs(2),
            &budget,
        );
        assert!(!newcomer.can_try(candidates[usize::from(expects_shortest)].account.id()));
        drop(waiting);
        assert!(!queue.has_waiters(candidates[1].account.id()));
        drop(head);
        assert!(!queue.has_waiters(candidates[0].account.id()));
    }
}

#[test]
fn queue_recheck_reuses_the_existing_target_until_eligibility_changes() {
    let candidates = (0..1_000)
        .map(|i| candidate_with_concurrency(&format!("acct_{i:04}"), 2, 2))
        .collect::<Vec<_>>();
    let mut context = context(RotationStrategy::Smart);
    context.policy = context
        .policy
        .with_smart_scheduling(SmartSchedulingConfig::new([1.0, 0.0, 1.0, 0.0, 0.0, 0.5]).unwrap());
    let queue = ConcurrencyWaitQueue::default();
    let budget = ConcurrencyWaitBudget::default();
    let mut waiting = CapacityWait::new(
        &queue,
        ConcurrencyQueuePolicy {
            max_waiting: 1,
            timeout: Duration::from_secs(5),
        },
        None,
        &budget,
    );
    let mut wait = |context: &gateway_core::account::AccountSelectionContext| {
        let targets = AccountSelector.wait_targets(&candidates, context, &waiting, None);
        assert!(
            AccountSelector
                .wait_for_capacity(&mut waiting, &targets, &candidates, context)
                .now_or_never()
                .is_none()
        );
    };
    wait(&context);
    let current = candidates[0].account.id();
    assert!(queue.has_waiters(current));
    let cost = allocation_counter::measure(|| wait(&context));
    assert!(cost.count_total < 10, "{cost:?}");
    context.excluded_accounts.insert(current.clone());
    wait(&context);
    assert!(!queue.has_waiters(current));
    assert!(queue.has_waiters(candidates[1].account.id()));
}

#[test]
fn queue_weight_does_not_widen_immediate_selection_tolerance() {
    let mut candidates = [
        candidate_with_concurrency("acct_a", 0, 2),
        candidate_with_concurrency("acct_b", 0, 2),
    ];
    candidates[0].signals.quota_remaining_rank = Some(10000);
    candidates[1].signals.quota_remaining_rank = Some(9000);
    let mut context = context(RotationStrategy::Smart);
    context.round_robin_cursor = 1;
    for queue_weight in [0.0, 10.0] {
        context.policy = context.policy.with_smart_scheduling(
            SmartSchedulingConfig::new([0.0, 1.0, 0.0, 0.0, 0.0, queue_weight]).unwrap(),
        );
        assert_eq!(
            AccountSelector
                .select(&candidates, &context)
                .unwrap()
                .candidate()
                .account
                .id()
                .as_str(),
            "acct_a"
        );
    }
    context.policy = context
        .policy
        .with_smart_scheduling(SmartSchedulingConfig::new([0.0, 0.0, 0.0, 0.0, 0.0, 1.0]).unwrap());
    // 仅开启排队系数时，立即可用的同权重账号按既有游标轮换
    assert_eq!(
        AccountSelector
            .select(&candidates, &context)
            .unwrap()
            .candidate()
            .account
            .id()
            .as_str(),
        "acct_b"
    );
}

#[test]
fn each_smart_weight_controls_its_signal_without_relaxing_capacity() {
    let mut candidates = [
        candidate_with_concurrency("acct_idle", 0, 10),
        candidate_with_concurrency("acct_healthy", 5, 10),
    ];
    candidates[0].signals.quota_remaining_rank = Some(1_000);
    candidates[1].signals.quota_remaining_rank = Some(9_000);
    candidates[0].signals.failure_rate_basis_points = Some(5_000);
    candidates[1].signals.failure_rate_basis_points = Some(0);
    candidates[0].signals.first_output_latency_ms = Some(30_000);
    candidates[1].signals.first_output_latency_ms = Some(1_000);
    for dimension in 0..4 {
        let mut weights = [0.0; 6];
        weights[dimension] = 1.0;
        let mut context = context(RotationStrategy::Smart);
        context.policy = context
            .policy
            .with_smart_scheduling(SmartSchedulingConfig::new(weights).unwrap());
        let selected = AccountSelector.select(&candidates, &context).unwrap();
        assert_eq!(
            selected.candidate().account.id().as_str(),
            if dimension == 0 {
                "acct_idle"
            } else {
                "acct_healthy"
            }
        );
        let mut saturated = candidates.clone();
        saturated[1].signals.in_flight = 10;
        assert_eq!(
            AccountSelector
                .select(&saturated, &context)
                .unwrap()
                .candidate()
                .account
                .id()
                .as_str(),
            "acct_idle"
        );
    }
}

#[test]
fn proportional_coefficients_preserve_near_best_rotation_and_diagnostics() {
    let mut candidates = [
        candidate_with_concurrency("acct_a", 0, 100),
        candidate_with_concurrency("acct_b", 0, 100),
        candidate_with_concurrency("acct_c", 0, 100),
    ];
    // 默认额度权重 0.8 下，9375 正好位于容差边界，9374 刚好超出
    for (candidate, quota) in candidates.iter_mut().zip([10_000, 9_375, 9_374]) {
        candidate.signals.quota_remaining_rank = Some(quota);
    }
    for scale in [1.0, 2.0, 5.0] {
        let mut context = context(RotationStrategy::Smart);
        context.policy = context.policy.with_smart_scheduling(
            SmartSchedulingConfig::new([scale, 0.8 * scale, scale, 0.5 * scale, 0.0, 0.0]).unwrap(),
        );
        let mut ids = Vec::new();
        for cursor in 0..4 {
            candidates.reverse();
            context.round_robin_cursor = cursor;
            ids.push(
                AccountSelector
                    .select(&candidates, &context)
                    .unwrap()
                    .candidate()
                    .account
                    .id()
                    .as_str()
                    .to_owned(),
            );
        }
        assert_eq!(ids, ["acct_a", "acct_b", "acct_a", "acct_b"]);
        let trace = gateway_core::diagnostics::TraceContext::new("req_scaled_weights");
        trace.account_selection(&candidates, &context, None);
        let snapshot = trace.snapshot().unwrap();
        let tolerance = snapshot["events"][0]["data"]["smartScoreTolerance"]
            .as_f64()
            .unwrap();
        assert!((tolerance - 0.05 * scale).abs() < 1e-12);
    }
}

#[test]
fn higher_weight_recovery_preserves_usable_soft_affinity() {
    for strategy in [
        RotationStrategy::Smart,
        RotationStrategy::Sticky,
        RotationStrategy::RoundRobin,
        RotationStrategy::QuotaResetPriority,
    ] {
        let mut candidates = [
            weighted_candidate("acct_affinity", 10, 0),
            weighted_candidate("acct_primary", 100, 3),
        ];
        let mut context = context(strategy);
        context.preferred_account = Some(candidates[0].account.id().clone());
        context.preferred_account_overrides_weight = true;
        for primary_in_flight in [3, 0] {
            candidates[1].signals.in_flight = primary_in_flight;
            let selected = AccountSelector.select(&candidates, &context).unwrap();
            assert_eq!(
                selected.candidate().account.id(),
                candidates[0].account.id()
            );
            assert_eq!(selected.preferred(), PreferredAccountSelection::Hit);
        }
        context
            .excluded_accounts
            .insert(candidates[0].account.id().clone());
        assert_eq!(
            AccountSelector
                .select(&candidates, &context)
                .unwrap()
                .candidate()
                .account
                .id(),
            candidates[1].account.id()
        );
    }
}

#[test]
fn missing_expired_and_duplicate_periods_do_not_inflate_reset_score() {
    let mut context = context(RotationStrategy::Smart);
    let mut candidate = candidate_with_concurrency("acct_partial", 0, 2);
    candidate.signals.quota_reset_at = Some(context.now + Duration::from_secs(1));
    candidate.signals.quota_reset_windows = Some(
        [
            (QuotaResetPeriod::Weekly, 86400),
            (QuotaResetPeriod::Weekly, 90000),
            (QuotaResetPeriod::Weekly, 0),
            (QuotaResetPeriod::FiveHour, 0),
        ]
        .map(|(period, delta)| AccountQuotaResetWindow {
            remaining_rank: None,
            period,
            reset_at: context.now + Duration::from_secs(delta),
        })
        .into(),
    );
    for scale in [1.0, 0.5] {
        let mut config = serde_json::to_value(
            SmartSchedulingConfig::new([0.0, 0.0, 0.0, 0.0, 1.0, 0.0]).unwrap(),
        )
        .unwrap();
        config["resetWindowWeights"] = json!({
            "weekly": 2.0*scale, "fiveHour": 4.0*scale, "monthly": 4.0*scale
        });
        context.policy = context
            .policy
            .with_smart_scheduling(serde_json::from_value(config).unwrap());
        let trace = gateway_core::diagnostics::TraceContext::new("req_partial");
        trace.account_selection(std::slice::from_ref(&candidate), &context, None);
        assert_eq!(
            trace.snapshot().unwrap()["events"][0]["data"]["candidates"][0]["smartScore"],
            0.1
        );
    }
}

#[test]
fn smart_prefers_recently_idle_accounts_and_disables_recent_load_with_zero_weight() {
    let candidates = (0..130)
        .map(|index| {
            let mut candidate = candidate_with_concurrency(&format!("acct_{index:03}"), 0, 8);
            candidate.signals.recent_requests = index / 2;
            candidate
        })
        .collect::<Vec<_>>();
    let mut context = context(RotationStrategy::Smart);
    for cursor in 0..260 {
        context.round_robin_cursor = cursor;
        let selected = AccountSelector.select(&candidates, &context).unwrap();
        assert_eq!(
            selected.candidate().account.id(),
            candidates[(cursor % 2) as usize].account.id()
        );
    }
    // 系数归零时由其余维度和轮换决定，近期负载退出比较
    context.policy = context
        .policy
        .with_smart_scheduling(SmartSchedulingConfig::new([0.0, 0.8, 1.0, 0.5, 0.0, 0.0]).unwrap());
    for cursor in 0..130 {
        context.round_robin_cursor = cursor;
        let selected = AccountSelector.select(&candidates, &context).unwrap();
        assert_eq!(
            selected.candidate().account.id(),
            candidates[cursor as usize].account.id()
        );
    }
}

#[test]
fn recent_load_respects_affinity_weight_capacity_and_configured_quota_weight() {
    let mut candidates = [
        candidate_with_concurrency("acct_busy", 0, 8),
        candidate_with_concurrency("acct_idle", 0, 8),
    ];
    candidates[0].signals.recent_requests = 20;
    let mut context = context(RotationStrategy::Smart);
    context.preferred_account = Some(candidates[0].account.id().clone());
    assert_eq!(
        AccountSelector
            .select(&candidates, &context)
            .unwrap()
            .candidate()
            .account
            .id()
            .as_str(),
        "acct_busy"
    );
    context.preferred_account = None;
    candidates[1].signals.in_flight = 8;
    assert_eq!(
        AccountSelector
            .select(&candidates, &context)
            .unwrap()
            .candidate()
            .account
            .id()
            .as_str(),
        "acct_busy"
    );
    candidates[1].signals.in_flight = 0;
    candidates[1].signals.quota_remaining_rank = Some(0);
    candidates[0].signals.quota_remaining_rank = Some(10_000);
    assert_eq!(
        AccountSelector
            .select(&candidates, &context)
            .unwrap()
            .candidate()
            .account
            .id()
            .as_str(),
        "acct_busy"
    );
    candidates[1].signals.quota_remaining_rank = Some(10_000);
    candidates[0].account = candidates[0]
        .account
        .clone()
        .with_scheduling(None, gateway_core::account::AccountWeight::new(2).unwrap());
    candidates[1].account = candidates[1]
        .account
        .clone()
        .with_scheduling(None, gateway_core::account::AccountWeight::new(1).unwrap());
    assert_eq!(
        AccountSelector
            .select(&candidates, &context)
            .unwrap()
            .candidate()
            .account
            .id()
            .as_str(),
        "acct_busy"
    );
}

#[test]
fn recent_model_load_competes_with_quota_and_cross_model_concurrency_before_score_filtering() {
    for weights in [
        [1.0, 0.1, 1.0, 0.0, 0.0, 0.0],
        [1.0, 0.8, 1.0, 0.5, 0.0, 0.0],
    ] {
        for limit in [6, 8] {
            for (hot_requests, cool_requests, cool_in_flight, cool_quota) in [
                (18, 0, 0, 9_000),
                (18, 0, 0, 7_000),
                (18, 0, 1, 10_000),
                (16, 4, 1, 9_000),
                (27, 3, 1, 7_000),
            ] {
                let mut candidates = [
                    candidate_with_concurrency("acct_hot", 0, limit),
                    candidate_with_concurrency("acct_cool", cool_in_flight, limit),
                ];
                candidates[0].signals.quota_remaining_rank = Some(10_000);
                candidates[0].signals.recent_requests = hot_requests;
                candidates[1].signals.quota_remaining_rank = Some(cool_quota);
                candidates[1].signals.recent_requests = cool_requests;
                let mut context = context(RotationStrategy::Smart);
                context.policy = context
                    .policy
                    .with_smart_scheduling(SmartSchedulingConfig::new(weights).unwrap());
                let selected = AccountSelector.select(&candidates, &context).unwrap();
                assert_eq!(selected.candidate().account.id().as_str(), "acct_cool");

                let trace = gateway_core::diagnostics::TraceContext::new("req_recent_score");
                trace.account_selection(&candidates, &context, Some(&selected));
                let snapshot = trace.snapshot().unwrap();
                let scores = &snapshot["events"][0]["data"]["candidates"];
                assert!(
                    scores[0]["smartScore"].as_f64().unwrap()
                        > scores[1]["smartScore"].as_f64().unwrap()
                );
            }
        }
    }
}

#[test]
fn recent_heat_does_not_dilute_concurrency_pressure_or_require_nonnegative_load_scores() {
    let mut candidates = [
        candidate_with_concurrency("acct_busy", 5, 6),
        candidate_with_concurrency("acct_idle", 4, 6),
    ];
    candidates[0].signals.quota_remaining_rank = Some(10_000);
    candidates[1].signals.quota_remaining_rank = Some(9_000);
    for candidate in &mut candidates {
        candidate.signals.recent_requests = 30;
    }
    let mut context = context(RotationStrategy::Smart);
    for quota_weight in [0.0, 0.8] {
        context.policy = context.policy.with_smart_scheduling(
            SmartSchedulingConfig::new([1.0, quota_weight, 0.0, 0.0, 0.0, 0.0]).unwrap(),
        );
        let selected = AccountSelector.select(&candidates, &context).unwrap();
        assert_eq!(selected.candidate().account.id().as_str(), "acct_idle");
        if quota_weight == 0.0 {
            let trace = gateway_core::diagnostics::TraceContext::new("req_negative_load");
            trace.account_selection(&candidates, &context, Some(&selected));
            assert!(
                trace.snapshot().unwrap()["events"][0]["data"]["candidates"][0]["smartScore"]
                    .as_f64()
                    .unwrap()
                    < 0.0
            );
        }
    }
}

#[test]
fn recent_load_remains_effective_without_a_concurrency_limit() {
    let mut candidates = [
        super::candidate("acct_hot", 0, None),
        super::candidate("acct_cool", 1, None),
    ];
    candidates[0].signals.recent_requests = u64::MAX;
    let mut context = context(RotationStrategy::Smart);
    context.policy = gateway_core::account::AccountSelectionPolicy::new(
        RotationStrategy::Smart,
        gateway_core::account::AccountConcurrency::new(0),
    );
    let selected = AccountSelector.select(&candidates, &context).unwrap();
    assert_eq!(selected.candidate().account.id().as_str(), "acct_cool");
}
