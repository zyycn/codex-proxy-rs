//! 验证重置窗口独立排序、相对系数及亲和与可用性边界

use std::time::Duration;

use gateway_core::account::{
    AccountCandidate, AccountQuotaResetWindow, AccountSelectionContext, AccountSelector,
    QuotaResetConfig, QuotaResetPeriod, RotationStrategy,
};

use super::{candidate, candidate_with_concurrency, context, weighted_candidate};

#[test]
fn planned_credit_changes_same_weight_order_until_its_deadline() {
    let mut context = context(RotationStrategy::QuotaResetPriority);
    let now = context.now;
    let minute = Duration::from_secs(60);
    let planned = now + minute * 2;
    let weekly_candidate = |id, reset_at| {
        let mut account = candidate(id, 0, None);
        account.signals.quota_reset_at = Some(reset_at);
        account.signals.quota_reset_windows = Some(
            [AccountQuotaResetWindow {
                remaining_rank: None,
                period: QuotaResetPeriod::Weekly,
                reset_at,
            }]
            .into(),
        );
        account
    };
    for (other_reset, after_deadline) in [(3, "acct_other"), (8, "acct_with_credit")] {
        let mut with_credit = weekly_candidate("acct_with_credit", now + minute * 6);
        with_credit.planned_weekly_reset = Some(planned);
        let candidates = [
            with_credit,
            weekly_candidate("acct_other", now + minute * other_reset),
        ];
        for weights in [[0.0, 0.0, 0.0], [0.0, 1.0, 0.0]] {
            context.policy = context
                .policy
                .with_quota_reset_window_weights(QuotaResetConfig::new(weights, 0).unwrap());
            for (at, expected) in [(now, "acct_with_credit"), (planned, after_deadline)] {
                context.now = at;
                let selected = AccountSelector.select(&candidates, &context).unwrap();
                assert_eq!(selected.candidate().account.id().as_str(), expected);
            }
        }
    }
}

#[test]
fn selected_windows_rank_strictly_without_mixing_runtime_scores_or_rotating_near_ties() {
    let mut context = context(RotationStrategy::QuotaResetPriority);
    let mut early_weekly = candidate("acct_early_weekly", 2, Some(100));
    early_weekly.signals.failure_rate_basis_points = Some(9_000);
    early_weekly.signals.first_output_latency_ms = Some(20_000);
    let mut late_weekly = candidate("acct_late_weekly", 0, Some(9_900));
    late_weekly.signals.failure_rate_basis_points = Some(0);
    late_weekly.signals.first_output_latency_ms = Some(10);
    for (candidate, short, weekly) in [
        (&mut early_weekly, 14_400, 6 * 86_400),
        (&mut late_weekly, 3_600, 6 * 86_400 + 43_200),
    ] {
        candidate.signals.quota_reset_at = Some(context.now + Duration::from_secs(short));
        candidate.signals.quota_reset_windows = Some(
            [
                (QuotaResetPeriod::FiveHour, short),
                (QuotaResetPeriod::Weekly, weekly),
            ]
            .map(|(period, seconds)| AccountQuotaResetWindow {
                remaining_rank: None,
                period,
                reset_at: context.now + Duration::from_secs(seconds),
            })
            .into(),
        );
    }
    let mut candidates = [early_weekly, late_weekly];
    for (weights, expected) in [
        ([0.0, 0.0, 0.0], "acct_late_weekly"),
        ([1.0, 0.0, 0.0], "acct_late_weekly"),
        ([0.0, 0.1, 0.0], "acct_early_weekly"),
        ([0.0, 1.0, 0.0], "acct_early_weekly"),
        ([0.0, 10.0, 0.0], "acct_early_weekly"),
        ([1.0, 0.1, 0.0], "acct_late_weekly"),
        ([10.0, 1.0, 0.0], "acct_late_weekly"),
        ([0.1, 10.0, 0.0], "acct_early_weekly"),
    ] {
        let minutes = if weights[0] > 0.0 && weights[1] > 0.0 {
            1440
        } else {
            0
        };
        context.policy = context
            .policy
            .with_quota_reset_window_weights(QuotaResetConfig::new(weights, minutes).unwrap());
        for cursor in 0..6 {
            context.round_robin_cursor = cursor;
            assert_eq!(
                AccountSelector
                    .select(&candidates, &context)
                    .unwrap()
                    .candidate()
                    .account
                    .id()
                    .as_str(),
                expected,
                "weights {weights:?}, cursor {cursor}"
            );
        }
    }
    context.preferred_account = Some(candidates[1].account.id().clone());
    let selected = AccountSelector.select(&candidates, &context).unwrap();
    assert_eq!(
        selected.candidate().account.id().as_str(),
        "acct_late_weekly"
    );
    assert_eq!(
        selected.preferred(),
        gateway_core::account::PreferredAccountSelection::Hit
    );

    context.preferred_account = None;
    candidates[0].signals.in_flight = 3;
    assert_eq!(
        AccountSelector
            .select(&candidates, &context)
            .unwrap()
            .candidate()
            .account
            .id()
            .as_str(),
        "acct_late_weekly"
    );
}

#[test]
fn earliest_reset_ignores_elapsed_windows_even_without_grouping() {
    let mut context = context(RotationStrategy::QuotaResetPriority);
    let now = context.now;
    let mut first = candidate("acct_first", 1, None);
    let mut second = candidate("acct_second", 0, None);
    first.signals.quota_reset_at = Some(now);
    first.signals.quota_reset_windows = Some(
        [
            (QuotaResetPeriod::FiveHour, 0),
            (QuotaResetPeriod::Weekly, 120),
        ]
        .map(|(period, delay)| AccountQuotaResetWindow {
            period,
            reset_at: now + Duration::from_secs(delay),
            remaining_rank: None,
        })
        .into(),
    );
    second.signals.quota_reset_at = Some(now + Duration::from_secs(60));
    let candidates = [first, second];
    for (delay, expected) in [(0, "acct_second"), (60, "acct_first")] {
        context.now = now + Duration::from_secs(delay);
        let selected = AccountSelector.select(&candidates, &context).unwrap();
        assert_eq!(selected.candidate().account.id().as_str(), expected);
    }
}

#[test]
fn missing_or_elapsed_selected_windows_do_not_fall_back_to_disabled_periods() {
    let mut context = context(RotationStrategy::QuotaResetPriority);
    context.policy = context
        .policy
        .with_quota_reset_window_weights(QuotaResetConfig::new([0.0, 0.0, 1.0], 0).unwrap());
    let mut known = candidate("acct_known_monthly", 1, None);
    known.signals.quota_reset_windows = Some(
        vec![AccountQuotaResetWindow {
            remaining_rank: None,
            period: QuotaResetPeriod::Monthly,
            reset_at: context.now + Duration::from_secs(30 * 86_400),
        }]
        .into(),
    );
    for reset_at in [
        None,
        Some(context.now),
        Some(context.now - Duration::from_secs(1)),
    ] {
        let mut missing = candidate("acct_earlier_other_period", 0, None);
        missing.signals.quota_reset_at = Some(context.now + Duration::from_secs(1));
        missing.signals.quota_reset_windows = Some(
            reset_at
                .into_iter()
                .map(|reset_at| AccountQuotaResetWindow {
                    remaining_rank: None,
                    period: QuotaResetPeriod::Monthly,
                    reset_at,
                })
                .collect::<Vec<_>>()
                .into(),
        );
        let candidates = [missing, known.clone()];
        assert_eq!(
            AccountSelector
                .select(&candidates, &context)
                .unwrap()
                .candidate()
                .account
                .id()
                .as_str(),
            "acct_known_monthly"
        );
    }
}

#[test]
fn nearby_plans_balance_weekly_remaining_and_load_without_chaining_deadlines() {
    let context = context(RotationStrategy::QuotaResetPriority);
    let minute = Duration::from_secs(60);
    let first = context.now + minute * 60;
    let weekly = |id, offset, rank, total| {
        let mut account = candidate(id, 0, Some(total));
        let reset_at = first + minute * 2880;
        account.signals.quota_reset_at = Some(reset_at);
        account.signals.quota_reset_windows = Some(
            [AccountQuotaResetWindow {
                period: QuotaResetPeriod::Weekly,
                reset_at,
                remaining_rank: Some(rank),
            }]
            .into(),
        );
        account.planned_weekly_reset = Some(first + offset);
        account
    };
    for weights in [[0.0; 3], [0.0, 1.0, 0.0]] {
        let mut candidates = [
            weekly("acct_first", Duration::ZERO, 2000, 2000),
            weekly("acct_second", minute * 17, 9000, 100),
            weekly(
                "acct_outside",
                minute * 30 + Duration::from_secs(1),
                10000,
                10000,
            ),
            candidate("acct_unknown", 0, Some(10000)),
        ];
        let check = |candidates: &[AccountCandidate], minutes, expected| {
            let mut ctx = context.clone();
            ctx.policy = ctx
                .policy
                .with_quota_reset_window_weights(QuotaResetConfig::new(weights, minutes).unwrap());
            let selected = AccountSelector.select(candidates, &ctx).unwrap();
            assert_eq!(selected.candidate().account.id().as_str(), expected);
        };
        check(&candidates, 0, "acct_first");
        check(&candidates, 30, "acct_second");
        candidates[1].signals.in_flight = 2;
        check(&candidates, 30, "acct_first");
        candidates[1].signals.in_flight = 0;
        candidates[1].signals.recent_requests = 20;
        check(&candidates, 30, "acct_first");
        candidates[2].planned_weekly_reset = Some(first + minute * 30);
        check(&candidates, 30, "acct_outside");
    }
}

#[test]
fn equal_group_scores_prefer_the_earlier_reset_in_both_orders() {
    let mut context = context(RotationStrategy::QuotaResetPriority);
    context.policy = context
        .policy
        .with_quota_reset_window_weights(QuotaResetConfig::new([0.0; 3], 30).unwrap());
    let mut early = candidate_with_concurrency("acct_first", 0, 5);
    let mut late = candidate_with_concurrency("acct_second", 1, 5);
    early.signals.quota_reset_at = Some(context.now + Duration::from_secs(60 * 60));
    late.signals.quota_reset_at = Some(context.now + Duration::from_secs(77 * 60));
    early.signals.quota_remaining_rank = Some(5_000);
    // 后者多出的 25 个百分点正好抵消 1/5 的并发占用，再多一个基点才应胜出
    for (remaining, expected) in [(7_500, "acct_first"), (7_501, "acct_second")] {
        late.signals.quota_remaining_rank = Some(remaining);
        let mut candidates = [early.clone(), late.clone()];
        for _ in 0..2 {
            let selected = AccountSelector.select(&candidates, &context).unwrap();
            assert_eq!(selected.candidate().account.id().as_str(), expected);
            candidates.reverse();
        }
    }
}

#[test]
fn tolerance_keeps_affinity_and_weight_and_reanchors_after_capacity_filtering() {
    let mut context = context(RotationStrategy::QuotaResetPriority);
    context.policy = context
        .policy
        .with_quota_reset_window_weights(QuotaResetConfig::new([0.0; 3], 30).unwrap());
    let mut candidates = [
        weighted_candidate("acct_lower", 1, 0),
        weighted_candidate("acct_early", 2, 2),
        weighted_candidate("acct_late", 2, 0),
    ];
    for (account, minutes) in candidates.iter_mut().zip([1, 2, 40]) {
        account.signals.quota_reset_at = Some(context.now + Duration::from_secs(minutes * 60));
    }
    let select = |accounts: &[AccountCandidate], ctx: &AccountSelectionContext| {
        AccountSelector
            .select(accounts, ctx)
            .unwrap()
            .candidate()
            .account
            .id()
            .clone()
    };
    assert_eq!(select(&candidates, &context).as_str(), "acct_early");
    context.preferred_account = Some(candidates[2].account.id().clone());
    assert_eq!(select(&candidates, &context).as_str(), "acct_late");
    context.preferred_account = None;
    candidates[1].signals.in_flight = 3;
    assert_eq!(select(&candidates, &context).as_str(), "acct_late");
}
