//! 账号领域测试入口，以及候选账号与调度输入构造辅助

mod duty;
mod location;
mod model_access;
mod proxy;
mod quota_reset_priority;
mod quota_settings;
mod recent_requests;
mod scope;
mod selection;
mod selection_diagnostics;
mod smart_scheduling;

mod error_protection;

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use serde_json::{Map, Value};

use gateway_core::account::{
    AccountAttemptFeedback, AccountCandidate, AccountConcurrencyLimit, AccountEligibilityPolicy,
    AccountFeedbackStats, AccountQuotaSignals, AccountRuntimeSignals, AccountSchedulingBlocker,
    AccountSelectionContext, AccountSelectionPolicy, AccountSelector, AccountStatus, AccountWeight,
    CredentialCasUpdate, CredentialRevision, CredentialState, OpaqueProviderData,
    PlaintextCredential, PreferredAccountSelection, ProviderAccount, ProviderAccountId,
    ProviderAccountIdentity, ProviderAccountUpdate, QuotaEvidence, QuotaState, RotationStrategy,
};
use gateway_core::routing::{
    ClientRoutingScope, FrozenAccountScope, ProviderKind, RuntimeAccount, RuntimeAccountDirectory,
};

fn account(id: &str) -> ProviderAccount {
    ProviderAccount::new(
        ProviderAccountId::new(id).expect("valid account"),
        ProviderKind::new("openai").expect("valid provider"),
        id.to_owned(),
        Some(format!("user-{id}")),
        "oauth".to_owned(),
        CredentialRevision::new(1).expect("valid revision"),
        Some(SystemTime::now() + Duration::from_secs(3600)),
    )
    .with_account_facts(
        true,
        CredentialState::Ready,
        QuotaState::unknown(),
        None,
        None,
    )
}

fn candidate(id: &str, in_flight: u32, remaining: Option<u64>) -> AccountCandidate {
    AccountCandidate {
        inherited_concurrency: None,
        planned_weekly_reset: None,
        account: account(id),
        signals: AccountRuntimeSignals {
            in_flight,
            client_key_in_flight: 0,
            recent_requests: 0,
            last_started_at: None,
            quota_reset_at: None,
            shift_usage: None,
            quota_reset_windows: None,
            quota_remaining_rank: remaining,
            cooldown: None,
            failure_rate_basis_points: None,
            first_output_latency_ms: None,
        },
    }
}

fn candidate_with_concurrency(id: &str, in_flight: u32, concurrency: u32) -> AccountCandidate {
    let mut candidate = candidate(id, in_flight, Some(100));
    candidate.account = candidate.account.with_scheduling(
        Some(AccountConcurrencyLimit::new(concurrency).expect("concurrency override")),
        AccountWeight::DEFAULT,
    );
    candidate
}

fn weighted_candidate(id: &str, weight: u16, in_flight: u32) -> AccountCandidate {
    let mut candidate = candidate(id, in_flight, None);
    candidate.account = candidate.account.with_scheduling(
        None,
        AccountWeight::new(weight).expect("valid account weight"),
    );
    candidate
}

#[test]
fn account_scheduling_should_default_and_resolve_concurrency_override() {
    let default = gateway_core::account::AccountConcurrency::new(12);
    let account = account("acct_scheduling_default");
    assert_eq!(account.concurrency_limit(), None);
    assert_eq!(account.weight(), AccountWeight::DEFAULT);
    assert_eq!(account.effective_concurrency(default), default);

    let limit = AccountConcurrencyLimit::new(7).expect("concurrency override");
    let weight = AccountWeight::new(80).expect("weight");
    let account = account.with_scheduling(Some(limit), weight);
    assert_eq!(account.concurrency_limit(), Some(limit));
    assert_eq!(account.weight(), weight);
    assert_eq!(account.effective_concurrency(default).get(), 7);
    assert!(AccountConcurrencyLimit::new(0).is_none());
    assert!(AccountWeight::new(0).is_none());
    assert!(AccountWeight::new(101).is_none());
}

fn context(strategy: RotationStrategy) -> AccountSelectionContext {
    AccountSelectionContext {
        policy: AccountSelectionPolicy::new(strategy, NonZeroU32::new(3).expect("positive")),
        now: SystemTime::now(),
        excluded_accounts: BTreeSet::new(),
        busy_accounts: Default::default(),
        preferred_account: None,
        bound_session_account: None,
        preferred_account_overrides_weight: false,
        round_robin_cursor: 0,
        eligibility: AccountEligibilityPolicy::Enforce,
        account_scope: None,
        reserved_concurrency: 0,
    }
}

#[test]
fn rotation_strategy_parse_should_round_trip_stable_wire_values() {
    for strategy in [
        RotationStrategy::Smart,
        RotationStrategy::QuotaResetPriority,
        RotationStrategy::RoundRobin,
        RotationStrategy::Sticky,
    ] {
        assert_eq!(RotationStrategy::parse(strategy.as_str()), Some(strategy));
    }
    assert_eq!(RotationStrategy::parse("unknown"), None);
}

#[test]
fn plaintext_credential_debug_should_redact_values() {
    let mut object = Map::new();
    object.insert("access_token".to_owned(), Value::from("secret-at"));
    let credential = PlaintextCredential::new(object);

    assert!(!format!("{credential:?}").contains("secret-at"));
}

#[test]
fn opaque_provider_data_should_not_expose_quota_values_in_debug() {
    let mut object = Map::new();
    object.insert("five_hour".to_owned(), Value::from("private-window"));
    let quota = OpaqueProviderData::new(object);

    assert!(!format!("{quota:?}").contains("private-window"));
}

#[test]
fn provider_account_identity_debug_should_redact_upstream_ids() {
    let identity = ProviderAccountIdentity::new(
        "private-user-id".to_owned(),
        Some("private-account-id".to_owned()),
    );
    let debug = format!("{identity:?}");

    assert!(!debug.contains("private-user-id"));
    assert!(!debug.contains("private-account-id"));
}

#[test]
fn account_fact_values_should_round_trip() {
    assert_eq!(
        CredentialState::parse(CredentialState::Banned.as_str()),
        Some(CredentialState::Banned)
    );
    assert_eq!(
        QuotaEvidence::parse("provider_denied"),
        Some(QuotaEvidence::ProviderDenied)
    );
}

#[test]
fn exhausted_quota_refresh_is_due_at_reset_or_provider_fallback() {
    let now = SystemTime::now();
    let observed_at = now - Duration::from_secs(60);
    let before_reset = QuotaState::exhausted(
        QuotaEvidence::ProviderDenied,
        observed_at,
        Some(now + Duration::from_secs(1)),
    );
    let after_reset = QuotaState::exhausted(
        QuotaEvidence::ProviderDenied,
        observed_at,
        Some(now - Duration::from_secs(1)),
    );
    let without_reset = QuotaState::exhausted(QuotaEvidence::ProviderDenied, observed_at, None);

    assert!(!before_reset.exhaustion_refresh_due(now, Duration::from_secs(30)));
    assert!(after_reset.exhaustion_refresh_due(now, Duration::from_secs(30)));
    assert!(without_reset.exhaustion_refresh_due(now, Duration::from_secs(30)));
    assert!(!without_reset.exhaustion_refresh_due(now, Duration::from_secs(120)));
}

#[test]
fn inconclusive_quota_observation_cannot_erase_confirmed_access() {
    let now = SystemTime::now();
    let exhausted = QuotaState::exhausted(QuotaEvidence::ProviderDenied, now, None);

    assert_eq!(
        exhausted
            .merge_observation(QuotaState::observed_unknown(now + Duration::from_secs(1)))
            .access(),
        gateway_core::account::QuotaAccessState::Exhausted
    );
    assert_eq!(
        exhausted
            .merge_observation(QuotaState::allowed(now + Duration::from_secs(1)))
            .access(),
        gateway_core::account::QuotaAccessState::Allowed
    );
}

#[test]
fn diagnostic_selection_bypasses_all_local_account_eligibility() {
    let observed_at = SystemTime::now();
    let exhausted = AccountCandidate {
        inherited_concurrency: None,
        planned_weekly_reset: None,
        account: account("acct_exhausted").with_account_facts(
            true,
            CredentialState::Ready,
            QuotaState::exhausted(QuotaEvidence::ProviderDenied, observed_at, None),
            None,
            None,
        ),
        signals: AccountRuntimeSignals {
            in_flight: 0,
            client_key_in_flight: 0,
            recent_requests: 0,
            last_started_at: None,
            quota_reset_at: None,
            shift_usage: None,
            quota_reset_windows: None,
            quota_remaining_rank: None,
            cooldown: None,
            failure_rate_basis_points: None,
            first_output_latency_ms: None,
        },
    };
    let disabled = AccountCandidate {
        inherited_concurrency: None,
        planned_weekly_reset: None,
        account: account("acct_disabled").with_account_facts(
            false,
            CredentialState::Ready,
            QuotaState::exhausted(QuotaEvidence::ProviderDenied, observed_at, None),
            None,
            None,
        ),
        signals: AccountRuntimeSignals {
            in_flight: 0,
            client_key_in_flight: 0,
            recent_requests: 0,
            last_started_at: None,
            quota_reset_at: None,
            shift_usage: None,
            quota_reset_windows: None,
            quota_remaining_rank: None,
            cooldown: None,
            failure_rate_basis_points: None,
            first_output_latency_ms: None,
        },
    };
    let mut context = context(RotationStrategy::Sticky);
    context.eligibility = AccountEligibilityPolicy::BypassForDiagnostic;

    assert_eq!(
        AccountSelector
            .select(std::slice::from_ref(&exhausted), &context)
            .map(|selection| selection.candidate().account.id()),
        Some(exhausted.account.id())
    );
    assert_eq!(
        AccountSelector
            .select(std::slice::from_ref(&disabled), &context)
            .map(|selection| selection.candidate().account.id()),
        Some(disabled.account.id())
    );
}

#[test]
fn selector_should_reject_a_preferred_account_outside_the_frozen_client_scope() {
    let allowed = candidate("acct_allowed", 0, None);
    let outside = candidate("acct_outside", 0, None);
    let directory = Arc::new(RuntimeAccountDirectory::new(BTreeMap::from([(
        allowed.account.id().clone(),
        RuntimeAccount::new(
            ProviderKind::new("openai").expect("provider"),
            BTreeSet::new(),
        ),
    )])));
    let mut context = context(RotationStrategy::Sticky);
    context.preferred_account = Some(outside.account.id().clone());
    context.account_scope = Some(Arc::new(FrozenAccountScope::new(
        directory,
        ClientRoutingScope::all_accounts(),
    )));

    let candidates = [outside, allowed];
    let selection = AccountSelector
        .select(&candidates, &context)
        .expect("allowed account should remain eligible");
    assert_eq!(selection.candidate().account.id().as_str(), "acct_allowed");
    assert_eq!(
        selection.preferred(),
        PreferredAccountSelection::Blocked(AccountSchedulingBlocker::OutsideClientScope)
    );
}

#[test]
fn disabled_account_should_not_be_schedulable() {
    let account = account("acct_disabled").with_account_facts(
        false,
        CredentialState::Ready,
        QuotaState::unknown(),
        None,
        None,
    );

    assert_eq!(
        account.status_projection(SystemTime::now(), None).status,
        AccountStatus::Disabled
    );
}

#[test]
fn rate_limited_projection_carries_only_the_active_cooldown_deadline() {
    let now = SystemTime::now();
    let active_until = now + Duration::from_secs(60);
    let account = account("acct_rate_limited");

    let active = account.status_projection(now, Some(active_until.into()));
    assert_eq!(active.status, AccountStatus::RateLimited);
    assert_eq!(active.cooldown, Some(active_until.into()));

    let elapsed = account.status_projection(now, Some((now - Duration::from_secs(1)).into()));
    assert_eq!(elapsed.status, AccountStatus::Normal);
    assert_eq!(elapsed.cooldown, None);
}

#[test]
fn account_without_upstream_identity_preserves_provider_credential_state() {
    let account = ProviderAccount::new(
        ProviderAccountId::new("acct_pending_identity").expect("valid account"),
        ProviderKind::new("openai").expect("valid provider"),
        "pending identity".to_owned(),
        None,
        "api_key".to_owned(),
        CredentialRevision::new(1).expect("valid revision"),
        Some(SystemTime::now() + Duration::from_secs(3600)),
    )
    .with_account_facts(
        true,
        CredentialState::Ready,
        QuotaState::unknown(),
        None,
        None,
    );

    assert_eq!(
        (
            account.credential_state(),
            account.status_projection(SystemTime::now(), None).status
        ),
        (CredentialState::Ready, AccountStatus::Normal)
    );
    let pending = account.with_account_facts(
        true,
        CredentialState::Unknown,
        QuotaState::unknown(),
        None,
        None,
    );
    assert_eq!(
        pending.status_projection(SystemTime::now(), None).status,
        AccountStatus::Error
    );
}

#[test]
fn smart_selector_should_prefer_lower_inflight_count() {
    let candidates = vec![
        candidate("acct_busy", 2, Some(100)),
        candidate("acct_idle", 0, Some(1)),
    ];
    let selected = AccountSelector
        .select(&candidates, &context(RotationStrategy::Smart))
        .expect("candidate available");

    assert_eq!(selected.candidate().account.id().as_str(), "acct_idle");
}

#[test]
fn smart_selector_should_prefer_lower_capacity_utilization_over_lower_inflight_count() {
    let candidates = [
        candidate_with_concurrency("acct_smaller", 1, 2),
        candidate_with_concurrency("acct_larger", 2, 10),
    ];

    let selected = AccountSelector
        .select(&candidates, &context(RotationStrategy::Smart))
        .expect("candidate available");

    assert_eq!(selected.candidate().account.id().as_str(), "acct_larger");
}

#[test]
fn selector_should_prioritize_the_highest_weight_for_every_rotation_strategy() {
    let candidates = vec![
        weighted_candidate("acct_low_weight", 1, 0),
        weighted_candidate("acct_high_weight", 100, 2),
    ];

    for strategy in [
        RotationStrategy::Smart,
        RotationStrategy::QuotaResetPriority,
        RotationStrategy::RoundRobin,
        RotationStrategy::Sticky,
    ] {
        let selected = AccountSelector
            .select(&candidates, &context(strategy))
            .expect("highest weight account should be eligible");
        assert_eq!(
            selected.candidate().account.id().as_str(),
            "acct_high_weight",
            "strategy {strategy:?} must select inside the highest weight tier"
        );
    }
}

#[test]
fn selector_should_not_let_soft_affinity_bypass_a_higher_weight_account() {
    let preferred = weighted_candidate("acct_preferred", 1, 0);
    let preferred_id = preferred.account.id().clone();
    let higher = weighted_candidate("acct_higher", 10, 0);
    let mut selection = context(RotationStrategy::Smart);
    selection.preferred_account = Some(preferred_id);
    let candidates = [preferred, higher];

    let selected = AccountSelector
        .select(&candidates, &selection)
        .expect("higher weight account should be eligible");

    assert_eq!(selected.candidate().account.id().as_str(), "acct_higher");
    assert_eq!(
        selected.preferred(),
        PreferredAccountSelection::Blocked(AccountSchedulingBlocker::LowerWeight)
    );
}

#[test]
fn selector_should_prioritize_affinity_over_weight_when_requested() {
    let candidates = [
        weighted_candidate("acct_preferred", 1, 0),
        weighted_candidate("acct_higher", 100, 0),
    ];
    for strategy in [
        RotationStrategy::Smart,
        RotationStrategy::QuotaResetPriority,
        RotationStrategy::RoundRobin,
        RotationStrategy::Sticky,
    ] {
        let mut selection = context(strategy);
        selection.preferred_account = Some(candidates[0].account.id().clone());
        selection.preferred_account_overrides_weight = true;
        let selected = AccountSelector
            .select(&candidates, &selection)
            .expect("preferred account");
        assert_eq!(
            (
                selected.candidate().account.id().as_str(),
                selected.preferred()
            ),
            ("acct_preferred", PreferredAccountSelection::Hit),
            "{strategy:?}"
        );
    }
}

#[test]
fn highest_priority_affinity_should_still_obey_existing_scheduling_constraints() {
    for blocker in [
        AccountSchedulingBlocker::Excluded,
        AccountSchedulingBlocker::ConcurrencyLimit,
        AccountSchedulingBlocker::LocalAvailability,
    ] {
        let mut candidates = [
            weighted_candidate("acct_preferred", 1, 0),
            weighted_candidate("acct_higher", 100, 0),
        ];
        let mut selection = context(RotationStrategy::Smart);
        selection.preferred_account = Some(candidates[0].account.id().clone());
        selection.preferred_account_overrides_weight = true;
        match blocker {
            AccountSchedulingBlocker::Excluded => {
                selection
                    .excluded_accounts
                    .insert(candidates[0].account.id().clone());
            }
            AccountSchedulingBlocker::ConcurrencyLimit => candidates[0].signals.in_flight = 3,
            AccountSchedulingBlocker::LocalAvailability => {
                candidates[0].signals.cooldown =
                    Some((selection.now + Duration::from_secs(60)).into())
            }
            _ => unreachable!("test cases"),
        }
        let selected = AccountSelector
            .select(&candidates, &selection)
            .expect("fallback account");
        assert_eq!(
            (
                selected.candidate().account.id().as_str(),
                selected.preferred()
            ),
            ("acct_higher", PreferredAccountSelection::Blocked(blocker))
        );
    }
}

#[test]
fn selector_should_fall_back_when_a_higher_weight_account_reaches_its_override() {
    let mut saturated = weighted_candidate("acct_high_weight", 100, 1);
    saturated.account = saturated.account.with_scheduling(
        Some(AccountConcurrencyLimit::new(1).expect("concurrency override")),
        AccountWeight::new(100).expect("weight"),
    );
    let fallback = weighted_candidate("acct_low_weight", 1, 0);
    let candidates = [saturated, fallback];

    let selected = AccountSelector
        .select(&candidates, &context(RotationStrategy::Smart))
        .expect("lower weight account should be used after saturation");

    assert_eq!(
        selected.candidate().account.id().as_str(),
        "acct_low_weight"
    );
}

#[test]
fn smart_selector_should_balance_signals_instead_of_using_lexicographic_load() {
    let mut healthy = candidate("acct_healthy", 1, Some(100));
    healthy.signals.failure_rate_basis_points = Some(0);
    healthy.signals.first_output_latency_ms = Some(100);
    let mut unhealthy = candidate("acct_unhealthy", 0, Some(0));
    unhealthy.signals.failure_rate_basis_points = Some(10_000);
    unhealthy.signals.first_output_latency_ms = Some(10_000);
    let candidates = vec![healthy, unhealthy];

    let selected = AccountSelector
        .select(&candidates, &context(RotationStrategy::Smart))
        .expect("candidate available");

    assert_eq!(selected.candidate().account.id().as_str(), "acct_healthy");
}

#[test]
fn smart_selector_should_report_a_schedulable_preferred_account_hit() {
    let fallback = candidate("acct_fallback", 0, Some(100));
    let preferred = candidate("acct_preferred", 0, Some(1));
    let preferred_id = preferred.account.id().clone();
    let mut selection = context(RotationStrategy::Smart);
    selection.preferred_account = Some(preferred_id);
    let candidates = vec![fallback, preferred];

    let selected = AccountSelector
        .select(&candidates, &selection)
        .expect("candidate available");

    assert_eq!(
        (
            selected.candidate().account.id().as_str(),
            selected.preferred(),
        ),
        ("acct_preferred", PreferredAccountSelection::Hit)
    );
}

#[test]
fn smart_selector_keeps_a_schedulable_preferred_account_despite_health_signals() {
    for (failure_rate, latency_ms) in [(10_000, 100), (0, 120_000)] {
        let mut fallback = candidate("acct_fallback", 0, Some(100));
        fallback.signals.failure_rate_basis_points = Some(0);
        fallback.signals.first_output_latency_ms = Some(100);
        let mut preferred = candidate("acct_preferred", 0, Some(100));
        preferred.signals.failure_rate_basis_points = Some(failure_rate);
        preferred.signals.first_output_latency_ms = Some(latency_ms);
        let mut selection = context(RotationStrategy::Smart);
        selection.preferred_account = Some(preferred.account.id().clone());
        let candidates = [fallback, preferred];

        let selected = AccountSelector
            .select(&candidates, &selection)
            .expect("preferred candidate available");

        assert_eq!(
            selected.candidate().account.id().as_str(),
            "acct_preferred",
            "failure rate {failure_rate}, latency {latency_ms}ms"
        );
        assert_eq!(selected.preferred(), PreferredAccountSelection::Hit);
    }
}

#[test]
fn smart_selector_should_escape_preferred_account_at_concurrency_limit() {
    let preferred = candidate("acct_preferred", 3, Some(100));
    let fallback = candidate("acct_fallback", 0, Some(1));
    let preferred_id = preferred.account.id().clone();
    let mut selection = context(RotationStrategy::Smart);
    selection.preferred_account = Some(preferred_id);
    let candidates = vec![preferred, fallback];

    let selected = AccountSelector
        .select(&candidates, &selection)
        .expect("fallback candidate available");

    assert_eq!(
        (
            selected.candidate().account.id().as_str(),
            selected.preferred(),
        ),
        (
            "acct_fallback",
            PreferredAccountSelection::Blocked(AccountSchedulingBlocker::ConcurrencyLimit),
        )
    );
}

#[test]
fn provider_quota_overlay_should_preserve_store_concurrency_facts() {
    let reset_at = SystemTime::now() + Duration::from_secs(60);
    let last_started_at = SystemTime::now();
    let signals = AccountRuntimeSignals {
        in_flight: 2,
        client_key_in_flight: 0,
        recent_requests: 0,
        last_started_at: Some(last_started_at),
        quota_reset_at: None,
        shift_usage: None,
        quota_reset_windows: None,
        quota_remaining_rank: None,
        cooldown: None,
        failure_rate_basis_points: None,
        first_output_latency_ms: None,
    }
    .with_provider_quota(Some(AccountQuotaSignals::new(Some(reset_at), Some(75))));

    assert_eq!(
        (
            signals.in_flight,
            signals.last_started_at,
            signals.quota_reset_at,
            signals.quota_remaining_rank,
        ),
        (2, Some(last_started_at), Some(reset_at), Some(75))
    );
}

#[test]
fn account_feedback_should_be_shared_by_strategy_but_isolated_by_provider() {
    let feedback = AccountFeedbackStats::default();
    let openai = ProviderKind::new("openai").expect("provider");
    let xai = ProviderKind::new("xai").expect("provider");
    let account = ProviderAccountId::new("acct_shared_id").expect("account");

    feedback.report(
        &openai,
        &account,
        AccountAttemptFeedback::Failed {
            first_output_ms: Some(1_200),
        },
    );

    assert_eq!(
        feedback.scheduling_signals(&openai, &account),
        (Some(2_000), Some(1_200))
    );
    assert_eq!(feedback.scheduling_signals(&xai, &account), (None, None));
}

#[test]
fn account_feedback_should_decay_failure_rate_after_success() {
    let feedback = AccountFeedbackStats::default();
    let provider = ProviderKind::new("openai").expect("provider");
    let account = ProviderAccountId::new("acct_feedback").expect("account");
    feedback.report(
        &provider,
        &account,
        AccountAttemptFeedback::Failed {
            first_output_ms: None,
        },
    );
    feedback.report(
        &provider,
        &account,
        AccountAttemptFeedback::Succeeded {
            first_output_ms: Some(800),
        },
    );

    assert_eq!(
        feedback.scheduling_signals(&provider, &account),
        (Some(1_600), Some(800))
    );
}

#[test]
fn smart_selector_should_use_provider_quota_rank_after_load_is_equal() {
    let candidates = vec![
        candidate("acct_low_quota", 0, Some(2_000)),
        candidate("acct_high_quota", 0, Some(8_000)),
    ];
    let selected = AccountSelector
        .select(&candidates, &context(RotationStrategy::Smart))
        .expect("candidate available");

    assert_eq!(
        selected.candidate().account.id().as_str(),
        "acct_high_quota"
    );
}

#[test]
fn quota_reset_selector_should_prefer_known_earliest_window() {
    let now = SystemTime::now();
    let unknown = candidate("acct_unknown", 0, None);
    let mut later = candidate("acct_later", 0, None);
    later.signals.quota_reset_at = Some(now + Duration::from_secs(120));
    let mut earlier = candidate("acct_earlier", 0, None);
    earlier.signals.quota_reset_at = Some(now + Duration::from_secs(60));
    let candidates = vec![unknown, later, earlier];
    let selected = AccountSelector
        .select(&candidates, &context(RotationStrategy::QuotaResetPriority))
        .expect("candidate available");

    assert_eq!(selected.candidate().account.id().as_str(), "acct_earlier");
}

#[test]
fn quota_reset_selector_should_use_capacity_utilization_as_load_tiebreaker() {
    let reset_at = SystemTime::now() + Duration::from_secs(60);
    let mut smaller = candidate_with_concurrency("acct_smaller", 1, 2);
    smaller.signals.quota_reset_at = Some(reset_at);
    let mut larger = candidate_with_concurrency("acct_larger", 2, 10);
    larger.signals.quota_reset_at = Some(reset_at);
    let candidates = [smaller, larger];

    let selected = AccountSelector
        .select(&candidates, &context(RotationStrategy::QuotaResetPriority))
        .expect("candidate available");

    assert_eq!(selected.candidate().account.id().as_str(), "acct_larger");
}

#[test]
fn smart_selector_should_prefer_sufficient_known_quota_over_unknown_after_load_is_equal() {
    let candidates = vec![
        candidate("acct_unknown", 0, None),
        candidate("acct_known", 0, Some(8_000)),
    ];
    let selected = AccountSelector
        .select(&candidates, &context(RotationStrategy::Smart))
        .expect("candidate available");

    assert_eq!(selected.candidate().account.id().as_str(), "acct_known");
}

#[test]
fn selector_should_reject_account_at_concurrency_limit() {
    let candidates = vec![
        candidate("acct_full", 3, Some(100)),
        candidate("acct_available", 2, Some(1)),
    ];
    let selected = AccountSelector
        .select(&candidates, &context(RotationStrategy::Smart))
        .expect("candidate available");

    assert_eq!(selected.candidate().account.id().as_str(), "acct_available");
}

#[test]
fn selector_should_skip_account_at_per_key_concurrency_limit() {
    let mut primary = candidate("acct_key_full", 1, Some(10_000));
    primary.account = primary
        .account
        .with_per_key_concurrency_limit(AccountConcurrencyLimit::new(1));
    primary.signals.client_key_in_flight = 1;
    let fallback = candidate("acct_fallback", 1, Some(1_000));
    let candidates = vec![primary.clone(), fallback.clone()];

    // 同一 Key 在主账号已达单 Key 上限时自动溢出到空闲账号
    let selected = AccountSelector
        .select(&candidates, &context(RotationStrategy::Smart))
        .expect("fallback candidate available");
    assert_eq!(selected.candidate().account.id().as_str(), "acct_fallback");
    // 仅有该主账号时返回 None 且纳入并发等待候选（保证严格亲和排队不跨号）
    let single = [primary.clone()];
    let smart = context(RotationStrategy::Smart);
    assert!(AccountSelector.select(&single, &smart).is_none());
    assert_eq!(
        AccountSelector.wait_candidates(&single, &smart).len(),
        1
    );

    // 另一 Key 的 client_key_in_flight 为 0 时仍可共用主账号剩余总并发
    let mut other_key_primary = primary;
    other_key_primary.signals.client_key_in_flight = 0;
    let other_candidates = [other_key_primary, fallback];
    let selected_other = AccountSelector
        .select(&other_candidates, &context(RotationStrategy::Smart))
        .expect("primary available for another key");
    assert_eq!(
        selected_other.candidate().account.id().as_str(),
        "acct_key_full"
    );
}

#[test]
fn reserved_pool_should_ignore_per_key_concurrency_limit() {
    let mut primary = candidate("acct_guardian", 0, Some(100));
    primary.account = primary
        .account
        .with_per_key_concurrency_limit(AccountConcurrencyLimit::new(1));
    primary.signals.client_key_in_flight = 1;

    let mut reserved_context = context(RotationStrategy::Smart);
    reserved_context.reserved_concurrency = 1;
    assert_eq!(reserved_context.per_key_concurrency_limit(&primary), None);
    let candidates = [primary];
    let selected = AccountSelector
        .select(&candidates, &reserved_context)
        .expect("reserved pool ignores per-key limit");
    assert_eq!(selected.candidate().account.id().as_str(), "acct_guardian");
}

#[test]
fn selector_should_allow_immediate_reuse_regardless_of_last_started_time() {
    let now = SystemTime::now();
    for last_started in [
        now - Duration::from_millis(1),
        now,
        now + Duration::from_secs(30),
    ] {
        let mut candidate = candidate("acct_recent", 1, None);
        candidate.signals.last_started_at = Some(last_started);
        let candidates = [candidate];
        let mut context = context(RotationStrategy::Sticky);
        context.now = now;
        context.preferred_account = Some(candidates[0].account.id().clone());
        let selected = AccountSelector
            .select(&candidates, &context)
            .expect("available slot");
        assert_eq!(selected.candidate().account.id().as_str(), "acct_recent");
        assert_eq!(selected.preferred(), PreferredAccountSelection::Hit);
    }
}

#[test]
fn sticky_selector_should_fall_back_when_requested_account_is_excluded() {
    let candidates = vec![
        candidate("acct_sticky", 0, None),
        candidate("acct_fallback", 0, None),
    ];
    let mut context = context(RotationStrategy::Sticky);
    let sticky = ProviderAccountId::new("acct_sticky").expect("valid account");
    context.preferred_account = Some(sticky.clone());
    context.excluded_accounts.insert(sticky);
    let selected = AccountSelector
        .select(&candidates, &context)
        .expect("fallback candidate available");

    assert_eq!(selected.candidate().account.id().as_str(), "acct_fallback");
}

#[test]
fn round_robin_selector_applies_the_frozen_cursor_in_stable_account_order() {
    let mut candidates = [
        candidate("acct_first", 0, None),
        candidate("acct_second", 0, None),
    ];
    let mut selection = context(RotationStrategy::RoundRobin);
    for _ in 0..2 {
        for (cursor, expected) in [(0, "acct_first"), (1, "acct_second")] {
            selection.round_robin_cursor = cursor;
            let selected = AccountSelector
                .select(&candidates, &selection)
                .expect("candidate available");
            assert_eq!(selected.candidate().account.id().as_str(), expected);
        }
        candidates.reverse();
    }
}

#[test]
fn round_robin_selector_should_honor_a_schedulable_preferred_account_before_the_cursor() {
    let candidates = vec![
        candidate("acct_first", 0, None),
        candidate("acct_second", 0, None),
    ];
    let mut context = context(RotationStrategy::RoundRobin);
    context.round_robin_cursor = 0;
    context.preferred_account =
        Some(ProviderAccountId::new("acct_second").expect("preferred account"));

    let selected = AccountSelector
        .select(&candidates, &context)
        .expect("preferred account available");

    assert_eq!(
        (
            selected.candidate().account.id().as_str(),
            selected.preferred(),
        ),
        ("acct_second", PreferredAccountSelection::Hit)
    );
}

#[test]
fn selector_should_honor_request_local_exclusion() {
    let candidates = vec![
        candidate("acct_first", 0, None),
        candidate("acct_second", 0, None),
    ];
    let mut context = context(RotationStrategy::Smart);
    context
        .excluded_accounts
        .insert(ProviderAccountId::new("acct_first").expect("valid account"));
    let selected = AccountSelector
        .select(&candidates, &context)
        .expect("second account available");

    assert_eq!(selected.candidate().account.id().as_str(), "acct_second");
}

#[test]
fn sticky_selector_should_prefer_requested_account() {
    let candidates = vec![
        candidate("acct_first", 0, None),
        candidate("acct_second", 0, None),
    ];
    let mut context = context(RotationStrategy::Sticky);
    context.preferred_account =
        Some(ProviderAccountId::new("acct_second").expect("valid sticky account"));
    let selected = AccountSelector
        .select(&candidates, &context)
        .expect("sticky account available");

    assert_eq!(selected.candidate().account.id().as_str(), "acct_second");
}

#[test]
fn sticky_selector_without_request_binding_should_reuse_latest_account() {
    let now = SystemTime::now();
    let mut older = candidate("acct_older", 0, Some(100));
    older.signals.last_started_at = Some(now - Duration::from_secs(20));
    let mut latest = candidate("acct_latest", 1, Some(1));
    latest.signals.last_started_at = Some(now - Duration::from_secs(10));
    let candidates = vec![older, latest];
    let selected = AccountSelector
        .select(&candidates, &context(RotationStrategy::Sticky))
        .expect("sticky candidate available");

    assert_eq!(selected.candidate().account.id().as_str(), "acct_latest");
}

#[test]
fn credential_cas_should_reject_profile_for_another_account() {
    let account_id = ProviderAccountId::new("acct_primary").expect("account id");
    let profile = ProviderAccountUpdate {
        account_id: ProviderAccountId::new("acct_other").expect("profile account id"),
        name: "other".to_owned(),
        email: None,
        plan_type: None,
    };
    assert!(
        CredentialCasUpdate::new(
            account_id,
            CredentialRevision::new(1).expect("revision"),
            profile,
            PlaintextCredential::new(Map::new()),
            false,
            Some(SystemTime::now() + Duration::from_secs(60)),
            None,
        )
        .is_err()
    );
}

#[test]
fn credential_cas_should_reject_refresh_schedule_without_refresh_token() {
    let account_id = ProviderAccountId::new("acct_primary").expect("account id");
    let profile = ProviderAccountUpdate {
        account_id: account_id.clone(),
        name: "primary".to_owned(),
        email: None,
        plan_type: None,
    };
    assert!(
        CredentialCasUpdate::new(
            account_id,
            CredentialRevision::new(1).expect("revision"),
            profile,
            PlaintextCredential::new(Map::new()),
            false,
            Some(SystemTime::now() + Duration::from_secs(60)),
            Some(SystemTime::now() + Duration::from_secs(30)),
        )
        .is_err()
    );
}

#[test]
fn enforced_eligibility_excludes_credential_errors_despite_quota_signals() {
    let mut banned = candidate("acct_banned", 0, Some(100));
    banned.account = banned.account.with_account_facts(
        true,
        CredentialState::Banned,
        QuotaState::unknown(),
        None,
        None,
    );
    let mut expired = candidate("acct_expired", 0, Some(100));
    expired.account = expired.account.with_account_facts(
        true,
        CredentialState::Expired,
        QuotaState::unknown(),
        None,
        None,
    );
    let mut invalid = candidate("acct_invalid", 0, Some(100));
    invalid.account = invalid.account.with_account_facts(
        true,
        CredentialState::Invalid,
        QuotaState::unknown(),
        None,
        None,
    );
    let healthy = candidate("acct_healthy", 0, Some(100));
    let candidates = vec![banned, expired, invalid, healthy];

    let selected = AccountSelector
        .select(&candidates, &context(RotationStrategy::Smart))
        .expect("healthy candidate available");

    assert_eq!(selected.candidate().account.id().as_str(), "acct_healthy");
}

#[test]
fn enforced_eligibility_excludes_authoritative_quota_exhaustion() {
    let mut exhausted = candidate("acct_exhausted", 0, Some(100));
    exhausted.account = exhausted.account.with_account_facts(
        true,
        CredentialState::Ready,
        QuotaState::exhausted(QuotaEvidence::ProviderDenied, SystemTime::now(), None),
        None,
        None,
    );
    let healthy = candidate("acct_healthy", 0, Some(100));
    let candidates = vec![exhausted, healthy];

    let selected = AccountSelector
        .select(&candidates, &context(RotationStrategy::Smart))
        .expect("healthy candidate available");

    assert_eq!(selected.candidate().account.id().as_str(), "acct_healthy");
}

#[test]
fn elapsed_quota_reset_does_not_fabricate_recovery() {
    let now = SystemTime::now();
    let mut exhausted = candidate("acct_exhausted", 0, Some(100));
    exhausted.account = exhausted.account.with_account_facts(
        true,
        CredentialState::Ready,
        QuotaState::exhausted(
            QuotaEvidence::ProviderDenied,
            now - Duration::from_secs(2),
            Some(now - Duration::from_secs(1)),
        ),
        None,
        None,
    );
    let healthy = candidate("acct_healthy", 0, Some(100));

    assert_eq!(
        exhausted.account.status_projection(now, None).status,
        AccountStatus::QuotaExhausted
    );
    let candidates = [exhausted, healthy];
    let selected = AccountSelector
        .select(&candidates, &context(RotationStrategy::Smart))
        .expect("healthy candidate available");
    assert_eq!(selected.candidate().account.id().as_str(), "acct_healthy");
}

#[test]
fn quota_deadline_releases_status_and_selection_at_the_same_instant() {
    let mut selection = context(RotationStrategy::Smart);
    let deadline = selection.now;
    let state = QuotaState::exhausted(
        QuotaEvidence::UsageLimitReached,
        deadline - Duration::from_secs(300),
        None,
    )
    .with_exhaustion_deadline(Some(deadline));
    let mut account = candidate("acct_window", 0, Some(100));
    account.account =
        account
            .account
            .with_account_facts(true, CredentialState::Ready, state, None, None);
    let candidates = [account];
    for (time, status) in [
        (
            deadline - Duration::from_nanos(1),
            AccountStatus::QuotaExhausted,
        ),
        (deadline, AccountStatus::Normal),
    ] {
        selection.now = time;
        assert_eq!(
            candidates[0].account.status_projection(time, None).status,
            status
        );
        assert_eq!(
            AccountSelector.select(&candidates, &selection).is_some(),
            status == AccountStatus::Normal
        );
    }
}

#[test]
fn due_probe_freeze_blocks_scheduling_and_remains_visible_as_rate_limited() {
    use gateway_core::account::{AccountCooldown, AccountCooldownKind};
    let mut candidates = [
        weighted_candidate("acct_frozen", 100, 0),
        weighted_candidate("acct_ready", 1, 0),
    ];
    let selection = context(RotationStrategy::Smart);
    candidates[0].signals.cooldown = Some(AccountCooldown {
        until: selection.now - Duration::from_secs(120),
        kind: AccountCooldownKind::CapacityFreezeProbe,
    });
    let projection = candidates[0]
        .account
        .status_projection(selection.now, candidates[0].signals.cooldown);
    assert_eq!(projection.status, AccountStatus::RateLimited);
    assert!(
        projection
            .cooldown
            .expect("freeze details")
            .kind
            .requires_probe()
    );
    let selected = AccountSelector
        .select(&candidates, &selection)
        .expect("available account");
    assert_eq!(selected.candidate().account.id().as_str(), "acct_ready");
}

#[test]
fn reserved_concurrency_uses_its_own_limit_without_reducing_normal_capacity() {
    let normal = context(RotationStrategy::Smart);
    let candidates = [candidate_with_concurrency("acct_reserved", 4, 5)];
    assert!(AccountSelector.select(&candidates, &normal).is_some());
    let capacity = AccountSelector
        .capacity_snapshot(&candidates, &normal)
        .unwrap();
    assert_eq!((capacity.used_slots(), capacity.total_slots()), (4, 5));

    let mut reserved = normal.clone();
    reserved.reserved_concurrency = 3;
    let candidates = [candidate_with_concurrency("acct_reserved", 2, 5)];
    assert!(AccountSelector.select(&candidates, &reserved).is_some());
    let capacity = AccountSelector
        .capacity_snapshot(&candidates, &reserved)
        .unwrap();
    assert_eq!((capacity.used_slots(), capacity.total_slots()), (2, 3));
    let full = [candidate_with_concurrency("acct_reserved", 3, 5)];
    assert!(AccountSelector.select(&full, &reserved).is_none());
    assert_eq!(AccountSelector.wait_candidates(&full, &reserved).len(), 1);
    assert!(AccountSelector.select(&full, &normal).is_some());

    // 独立额度可以大于账号普通上限，极值不能回绕成无限并发
    reserved.reserved_concurrency = u32::MAX;
    assert_eq!(reserved.concurrency_limit(&candidates[0]).get(), u32::MAX);
    assert_eq!(normal.concurrency_limit(&candidates[0]).get(), 5);
}

#[test]
fn reserved_capacity_stays_bounded_when_normal_concurrency_is_unlimited() {
    let candidates = [candidate("acct_unlimited", 3, None)];
    let mut normal = context(RotationStrategy::Smart);
    normal.policy = AccountSelectionPolicy::new(
        RotationStrategy::Smart,
        gateway_core::account::AccountConcurrency::Unlimited,
    );
    assert!(AccountSelector.select(&candidates, &normal).is_some());
    assert!(
        AccountSelector
            .capacity_snapshot(&candidates, &normal)
            .is_none()
    );
    let mut reserved = normal;
    reserved.reserved_concurrency = 3;
    assert!(AccountSelector.select(&candidates, &reserved).is_none());
    let capacity = AccountSelector
        .capacity_snapshot(&candidates, &reserved)
        .unwrap();
    assert_eq!((capacity.used_slots(), capacity.total_slots()), (3, 3));
}
