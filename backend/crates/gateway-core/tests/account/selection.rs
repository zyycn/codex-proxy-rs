//! 验证账号选择、容量限制与失败反馈的衰减和并发更新

use std::time::{Duration, Instant};

use gateway_core::account::{
    AccountAttemptFeedback, AccountCandidate, AccountFeedbackStats, AccountSelector,
    ProviderAccountId, RotationStrategy,
};
use gateway_core::routing::ProviderKind;

use super::{candidate, candidate_with_concurrency, context};

const FAILURE_RATE_HALF_LIFE: Duration = Duration::from_secs(15 * 60);

#[test]
fn unlimited_account_concurrency_preserves_overrides_and_finite_scores() {
    use gateway_core::account::{AccountConcurrency, AccountSelectionPolicy};

    for strategy in [
        RotationStrategy::Smart,
        RotationStrategy::RoundRobin,
        RotationStrategy::Sticky,
        RotationStrategy::QuotaResetPriority,
    ] {
        let mut context = context(strategy);
        context.policy = AccountSelectionPolicy::new(strategy, AccountConcurrency::Unlimited);
        let candidates = [
            candidate("acct_unlimited", u32::MAX, None),
            candidate_with_concurrency("acct_limited", 2, 2),
        ];
        assert_eq!(
            AccountSelector
                .select(&candidates, &context)
                .expect("unlimited remains eligible")
                .candidate()
                .account
                .id()
                .as_str(),
            "acct_unlimited"
        );
        assert!(AccountSelector.select(&candidates[1..], &context).is_none());
        assert!(
            AccountSelector
                .capacity_snapshot(&candidates, &context)
                .is_none()
        );
        let trace = gateway_core::diagnostics::TraceContext::new("req_unlimited_concurrency");
        trace.account_selection(
            &candidates,
            &context,
            AccountSelector.select(&candidates, &context).as_ref(),
        );
        if strategy == RotationStrategy::Smart {
            let snapshot = trace.snapshot().expect("trace");
            assert!(
                snapshot["events"][0]["data"]["candidates"][0]["smartScore"]
                    .as_f64()
                    .expect("finite score")
                    .is_finite()
            );
        }
        let mut recent = candidate("acct_unlimited", u32::MAX, None);
        recent.signals.last_started_at = Some(context.now);
        assert!(AccountSelector.select(&[recent], &context).is_some());
    }
}

#[test]
fn unavailable_unlimited_account_does_not_hide_the_finite_pool_capacity() {
    use gateway_core::account::{
        AccountConcurrency, AccountSelectionPolicy, CredentialState, QuotaState,
    };
    let mut context = context(RotationStrategy::Smart);
    context.policy =
        AccountSelectionPolicy::new(RotationStrategy::Smart, AccountConcurrency::Unlimited);
    let mut unavailable = candidate("acct_disabled", 0, None);
    unavailable.account = unavailable.account.with_account_facts(
        false,
        CredentialState::Ready,
        QuotaState::unknown(),
        None,
        None,
    );
    let finite = candidate_with_concurrency("acct_limited", 1, 2);
    let capacity = AccountSelector
        .capacity_snapshot(&[unavailable, finite], &context)
        .expect("finite available pool");
    assert_eq!((capacity.used_slots(), capacity.total_slots()), (1, 2));
}

fn feedback_subject() -> (AccountFeedbackStats, ProviderKind, ProviderAccountId) {
    (
        AccountFeedbackStats::default(),
        ProviderKind::new("openai").expect("valid provider"),
        ProviderAccountId::new("acct_decay").expect("valid account"),
    )
}

fn report_failure(
    feedback: &AccountFeedbackStats,
    provider: &ProviderKind,
    account: &ProviderAccountId,
    observed_at: Instant,
) {
    feedback.report_at(
        provider,
        account,
        AccountAttemptFeedback::Failed {
            first_output_ms: None,
        },
        observed_at,
    );
}

#[test]
fn candidate_health_and_recent_load_lookups_do_not_allocate() {
    let feedback = AccountFeedbackStats::default();
    let provider = ProviderKind::new("openai").unwrap();
    let accounts = (0..1_000)
        .map(|index| ProviderAccountId::new(format!("acct_{index}")).unwrap())
        .collect::<Vec<_>>();
    let now = Instant::now();
    for account in accounts.iter().step_by(2) {
        feedback.report_at(
            &provider,
            account,
            AccountAttemptFeedback::Succeeded {
                first_output_ms: Some(125),
            },
            now,
        );
        feedback.record_request_at(&provider, account, "model", now, now);
    }

    let allocations = allocation_counter::measure(|| {
        for (index, account) in accounts.iter().enumerate() {
            let health = feedback.scheduling_signals(&provider, account);
            let load = feedback.recent_requests(&provider, account, Some("model"));
            if index.is_multiple_of(2) {
                assert_eq!((health, load), ((Some(0), Some(125)), 1));
            } else {
                assert_eq!((health, load), ((None, None), 0));
            }
        }
    });
    assert_eq!(allocations.count_total, 0, "{allocations:?}");
}

#[test]
fn capacity_rejections_should_raise_failure_rate_faster_than_regular_failures() {
    let (feedback, provider, account) = feedback_subject();
    let observed_at = Instant::now();
    let mut failure_rates = Vec::new();
    for _ in 0..2 {
        feedback.report_at(
            &provider,
            &account,
            AccountAttemptFeedback::CapacityRejected {
                first_output_ms: None,
            },
            observed_at,
        );
        failure_rates.push(
            feedback
                .scheduling_signals_at(&provider, &account, observed_at)
                .0,
        );
    }

    assert_eq!(failure_rates, [Some(4_000), Some(6_400)]);
}

#[test]
fn capacity_failure_rate_should_keep_time_decay_and_success_recovery() {
    let (feedback, provider, account) = feedback_subject();
    let observed_at = Instant::now();
    feedback.report_at(
        &provider,
        &account,
        AccountAttemptFeedback::CapacityRejected {
            first_output_ms: Some(100),
        },
        observed_at,
    );
    let recovered_at = observed_at + FAILURE_RATE_HALF_LIFE;
    feedback.report_at(
        &provider,
        &account,
        AccountAttemptFeedback::Succeeded {
            first_output_ms: Some(200),
        },
        recovered_at,
    );

    assert_eq!(
        feedback.scheduling_signals_at(&provider, &account, recovered_at),
        (Some(1_600), Some(120)),
    );
}

#[test]
fn account_failure_rate_halves_each_half_life() {
    let (feedback, provider, account) = feedback_subject();
    let observed_at = Instant::now();
    report_failure(&feedback, &provider, &account, observed_at);

    for (periods, expected) in [(0, 2_000), (1, 1_000), (2, 500)] {
        let now = observed_at + FAILURE_RATE_HALF_LIFE * periods;
        let (failure_rate, _) = feedback.scheduling_signals_at(&provider, &account, now);
        assert_eq!(failure_rate, Some(expected), "after {periods} half-lives");
    }
}

#[test]
fn account_failure_rate_should_decay_before_applying_a_new_sample() {
    let (feedback, provider, account) = feedback_subject();
    let observed_at = Instant::now();
    report_failure(&feedback, &provider, &account, observed_at);
    feedback.report_at(
        &provider,
        &account,
        AccountAttemptFeedback::Succeeded {
            first_output_ms: None,
        },
        observed_at + FAILURE_RATE_HALF_LIFE,
    );

    let failure_rate = feedback
        .scheduling_signals_at(&provider, &account, observed_at + FAILURE_RATE_HALF_LIFE)
        .0;

    assert_eq!(failure_rate, Some(800));
}

#[test]
fn concurrent_account_failures_should_not_lose_samples() {
    let (feedback, provider, account) = feedback_subject();
    let observed_at = Instant::now();
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| report_failure(&feedback, &provider, &account, observed_at));
        }
    });

    let failure_rate = feedback
        .scheduling_signals_at(&provider, &account, observed_at)
        .0;

    assert_eq!(failure_rate, Some(8_322));
}
fn smart_selection_ids(candidates: &[AccountCandidate]) -> Vec<&str> {
    let mut selection = context(RotationStrategy::Smart);
    (0..20)
        .map(|cursor| {
            selection.round_robin_cursor = cursor;
            AccountSelector
                .select(candidates, &selection)
                .expect("candidate available")
                .candidate()
                .account
                .id()
                .as_str()
        })
        .collect()
}

#[test]
fn smart_selector_should_rotate_despite_small_signal_differences() {
    for signal in ["quota", "latency", "load", "failure"] {
        let mut candidates = [
            candidate_with_concurrency("acct_a", 0, 100),
            candidate_with_concurrency("acct_b", 0, 100),
        ];
        match signal {
            "quota" => {
                candidates[0].signals.quota_remaining_rank = Some(600);
                candidates[1].signals.quota_remaining_rank = Some(601);
            }
            "latency" => {
                candidates[0].signals.first_output_latency_ms = Some(2_500);
                candidates[1].signals.first_output_latency_ms = Some(2_501);
            }
            "load" => candidates[0].signals.in_flight = 1,
            "failure" => candidates[0].signals.failure_rate_basis_points = Some(1),
            _ => unreachable!(),
        }
        let selected = smart_selection_ids(&candidates);

        assert_eq!(selected, ["acct_a", "acct_b"].repeat(10), "{signal}");
    }
}

#[test]
fn smart_selector_should_keep_rotation_order_when_nearby_scores_cross() {
    let mut candidates = [
        candidate("acct_a", 0, Some(8_000)),
        candidate("acct_b", 0, Some(8_001)),
        candidate("acct_worse", 0, Some(2_000)),
    ];
    let mut selection = context(RotationStrategy::Smart);
    let mut selected = Vec::new();
    for cursor in 0..20 {
        selection.round_robin_cursor = cursor;
        for candidate in &mut candidates {
            match candidate.account.id().as_str() {
                "acct_a" => candidate.signals.quota_remaining_rank = Some(8_000 + cursor % 2),
                "acct_b" => candidate.signals.quota_remaining_rank = Some(8_001 - cursor % 2),
                _ => {}
            }
        }
        candidates.reverse();
        selected.push(
            AccountSelector
                .select(&candidates, &selection)
                .expect("candidate available")
                .candidate()
                .account
                .id()
                .as_str()
                .to_owned(),
        );
    }

    assert_eq!(selected, ["acct_a", "acct_b"].repeat(10));
}

#[test]
fn smart_selector_should_only_rotate_among_candidates_close_to_the_best() {
    let candidates = [
        candidate("acct_a", 0, Some(10_000)),
        candidate("acct_b", 0, Some(9_500)),
        candidate("acct_c", 0, Some(9_000)),
    ];

    assert_eq!(
        smart_selection_ids(&candidates),
        ["acct_a", "acct_b"].repeat(10)
    );
}

#[test]
fn smart_selector_should_preserve_material_signal_advantages() {
    for signal in ["quota", "latency", "load", "failure"] {
        let mut candidates = [
            candidate_with_concurrency("acct_a", 0, 10),
            candidate_with_concurrency("acct_b", 0, 10),
        ];
        match signal {
            "quota" => {
                candidates[0].signals.quota_remaining_rank = Some(600);
                candidates[1].signals.quota_remaining_rank = Some(2_600);
            }
            "latency" => {
                candidates[0].signals.first_output_latency_ms = Some(20_000);
                candidates[1].signals.first_output_latency_ms = Some(2_500);
            }
            "load" => candidates[0].signals.in_flight = 1,
            "failure" => candidates[0].signals.failure_rate_basis_points = Some(2_000),
            _ => unreachable!(),
        }

        assert_eq!(smart_selection_ids(&candidates), ["acct_b"; 20], "{signal}");
    }
}

#[test]
fn smart_selector_should_balance_actual_load_against_remaining_quota() {
    let mut candidates = [
        candidate_with_concurrency("acct_a", 0, 10),
        candidate_with_concurrency("acct_b", 1, 10),
    ];
    candidates[0].signals.quota_remaining_rank = Some(600);
    candidates[1].signals.quota_remaining_rank = Some(2_600);

    assert_eq!(smart_selection_ids(&candidates), ["acct_b"; 20]);
}

#[test]
fn smart_selector_ranks_unknown_quota_between_low_and_high_at_equal_load() {
    for (quota_a, quota_b, expected) in [
        (Some(8_000), Some(2_000), "acct_a"),
        (Some(600), None, "acct_b"),
        (Some(8_000), None, "acct_a"),
    ] {
        let mut candidates = [
            candidate("acct_a", 0, quota_a),
            candidate("acct_b", 0, quota_b),
        ];
        for _ in 0..2 {
            assert_eq!(
                smart_selection_ids(&candidates),
                [expected; 20],
                "quota ranks {quota_a:?} and {quota_b:?}"
            );
            candidates.reverse();
        }
    }
}
