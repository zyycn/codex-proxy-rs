//! 验证插件调度的候选边界、亲和覆盖、复合规则和延迟隔离

use std::{collections::BTreeSet, num::NonZeroU32, sync::Arc};

use futures::{executor::block_on, future::BoxFuture};
use gateway_core::{
    account::{
        AccountCandidate, AccountEligibilityPolicy, AccountRuntimeSignals, AccountSelection,
        AccountSelectionContext, AccountSelectionPolicy, AccountWeight, CredentialRevision,
        CredentialState, PreferredAccountSelection, ProviderAccount, ProviderAccountId, QuotaState,
        RotationStrategy,
    },
    engine::{
        ModelRequestId,
        policy::{
            AccountPolicyError, AccountScheduleDecision, AccountScheduleInput,
            AccountScheduleOwnership, AccountScheduleRule, ModelRouteDecision, ModelRouteInput,
            RequestPolicyContext, RequestPolicyFault, RequestPolicyPlan,
        },
    },
    policy::ClientApiKeyId,
    routing::ProviderKind,
    routing::extensions::{ExtensionSetId, ExtensionSetLease, ExtensionSetReference},
};

#[derive(Debug)]
struct Scheduler(std::sync::Mutex<AccountScheduleDecision>);

impl RequestPolicyPlan for Scheduler {
    fn route_model(
        &self,
        _: ModelRouteInput,
    ) -> BoxFuture<'static, Result<ModelRouteDecision, RequestPolicyFault>> {
        Box::pin(async { Ok(ModelRouteDecision::Unhandled) })
    }

    fn schedule_account(
        &self,
        _: AccountScheduleInput,
    ) -> BoxFuture<'static, Result<AccountScheduleDecision, RequestPolicyFault>> {
        let decision = self.0.lock().unwrap().clone();
        Box::pin(async move { Ok(decision) })
    }
}

struct Lease;
impl ExtensionSetLease for Lease {
    fn is_ready(&self) -> bool {
        true
    }
}

fn account_id(id: &str) -> ProviderAccountId {
    ProviderAccountId::new(id.to_owned()).unwrap()
}

fn candidate(id: &str) -> AccountCandidate {
    candidate_for(id, "openai")
}

fn candidate_for(id: &str, provider: &str) -> AccountCandidate {
    AccountCandidate {
        inherited_concurrency: None,
        planned_weekly_reset: None,
        account: ProviderAccount::new(
            account_id(id),
            ProviderKind::new(provider).unwrap(),
            id.into(),
            None,
            "test".into(),
            CredentialRevision::new(1).unwrap(),
            None,
        )
        .with_account_facts(
            true,
            CredentialState::Ready,
            QuotaState::unknown(),
            None,
            None,
        )
        .with_scheduling(None, AccountWeight::new(100).unwrap()),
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
        },
    }
}

fn policy(choice: Option<&'static str>) -> RequestPolicyContext {
    policy_decision(choice.map_or_else(
        || delegate(vec![]),
        |id| AccountScheduleDecision::Pick(account_id(id)),
    ))
}

fn exclude(id: &str) -> AccountScheduleRule {
    AccountScheduleRule::Exclude {
        account_id: account_id(id),
    }
}

fn delay(id: &str, ms: u32) -> AccountScheduleRule {
    AccountScheduleRule::Delay {
        account_id: account_id(id),
        delay_ms: NonZeroU32::new(ms).unwrap(),
    }
}

fn score(id: &str, score: u8) -> AccountScheduleRule {
    AccountScheduleRule::Score {
        account_id: account_id(id),
        score,
    }
}

fn delegate(rules: Vec<AccountScheduleRule>) -> AccountScheduleDecision {
    AccountScheduleDecision::Delegate { rules }
}

fn policy_decision(decision: AccountScheduleDecision) -> RequestPolicyContext {
    policy_with_scheduler(Arc::new(Scheduler(decision.into())))
}

fn policy_with_scheduler(scheduler: Arc<Scheduler>) -> RequestPolicyContext {
    RequestPolicyContext::new(
        scheduler,
        ExtensionSetReference::new(
            ExtensionSetId::new("scheduler-test".into()).unwrap(),
            Arc::new(Lease),
        ),
        ModelRequestId::new("req_scheduler").unwrap(),
        ClientApiKeyId::new("scheduler-key").unwrap(),
        vec![],
    )
}

fn context() -> AccountSelectionContext {
    let mut selection = AccountSelectionContext::new(
        AccountSelectionPolicy::new(RotationStrategy::Sticky, NonZeroU32::new(2).unwrap()),
        AccountEligibilityPolicy::Enforce,
    );
    selection.preferred_account = Some(account_id("acct_a"));
    selection.preferred_account_overrides_weight = true;
    selection
}

fn evaluate<'a>(
    request: &RequestPolicyContext,
    candidates: &'a [AccountCandidate],
    selection: &mut AccountSelectionContext,
    ownership: AccountScheduleOwnership<'_>,
) -> Result<Option<AccountSelection<'a>>, AccountPolicyError> {
    block_on(request.select_account(
        NonZeroU32::MIN,
        candidates[0].account.provider(),
        None,
        candidates,
        selection,
        ownership,
    ))
}

#[test]
fn scheduler_can_override_soft_affinity_and_reports_the_override() {
    block_on(async {
        let candidates = [candidate("acct_a"), candidate("acct_b")];
        let selected = policy(Some("acct_b"))
            .select_account(
                NonZeroU32::new(1).unwrap(),
                &ProviderKind::new("openai").unwrap(),
                Some("demo-model"),
                &candidates,
                &mut context(),
                Default::default(),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (
                selected.candidate().account.id().as_str(),
                selected.preferred()
            ),
            ("acct_b", PreferredAccountSelection::OverriddenByPolicy)
        );
    });
}

#[test]
fn delegated_scheduler_keeps_builtin_affinity() {
    block_on(async {
        let candidates = [candidate("acct_a"), candidate("acct_b")];
        let selected = policy(None)
            .select_account(
                NonZeroU32::new(1).unwrap(),
                &ProviderKind::new("openai").unwrap(),
                None,
                &candidates,
                &mut context(),
                Default::default(),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (
                selected.candidate().account.id().as_str(),
                selected.preferred()
            ),
            ("acct_a", PreferredAccountSelection::Hit)
        );
    });
}

#[test]
fn explicit_plugin_choices_override_native_soft_affinity() {
    block_on(async {
        let mut candidates = [candidate("acct_a"), candidate("acct_b")];
        candidates[0].account = candidates[0]
            .account
            .clone()
            .with_scheduling(None, AccountWeight::new(10).unwrap());
        let mut selection_context = context();
        selection_context.policy =
            AccountSelectionPolicy::new(RotationStrategy::Smart, NonZeroU32::new(2).unwrap())
                .with_smart_scheduling(
                    gateway_core::account::SmartSchedulingConfig::new([
                        1.0, 0.8, 1.0, 0.5, 0.0, 0.0,
                    ])
                    .unwrap(),
                );
        for chosen in [Some("acct_a"), Some("acct_b"), None] {
            let selected = policy(chosen)
                .select_account(
                    NonZeroU32::new(1).unwrap(),
                    &ProviderKind::new("openai").unwrap(),
                    None,
                    &candidates,
                    &mut selection_context,
                    Default::default(),
                )
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                selected.candidate().account.id().as_str(),
                chosen.unwrap_or("acct_a")
            );
            let expected = match chosen {
                Some("acct_a") => PreferredAccountSelection::Hit,
                Some(_) => PreferredAccountSelection::OverriddenByPolicy,
                None => PreferredAccountSelection::Hit,
            };
            assert_eq!(selected.preferred(), expected);
        }
    });
}

#[test]
fn scheduler_cannot_select_outside_the_hard_bound_candidate_pool() {
    block_on(async {
        let candidates = [candidate("acct_a"), candidate("acct_b")];
        let mut context = context();
        context.excluded_accounts.insert(account_id("acct_b"));
        let result = policy(Some("acct_b"))
            .select_account(
                NonZeroU32::new(1).unwrap(),
                &ProviderKind::new("openai").unwrap(),
                None,
                &candidates,
                &mut context,
                Default::default(),
            )
            .await;
        assert!(matches!(result, Err(AccountPolicyError::Fault)));
    });
}

#[test]
fn repeated_delays_update_only_the_current_attempt_and_preserve_wait_eligibility() {
    block_on(async {
        let provider = ProviderKind::new("openai").unwrap();
        let candidates = [candidate("acct_a"), candidate("acct_b")];
        let id = account_id("acct_a");
        let scheduler = Arc::new(Scheduler(delegate(vec![delay("acct_a", 5000)]).into()));
        let policy = policy_with_scheduler(scheduler.clone());
        let mut selection = context();
        let select = async |attempt, selection: &mut AccountSelectionContext| {
            policy
                .clone()
                .select_account(
                    NonZeroU32::new(attempt).unwrap(),
                    &provider,
                    None,
                    &candidates,
                    selection,
                    Default::default(),
                )
                .await
        };
        let result = select(1, &mut selection).await.unwrap().unwrap();
        assert_eq!(result.candidate().account.id(), &account_id("acct_b"));
        assert!(!result.is_policy_choice());
        assert!(gateway_core::account::AccountSelector.can_wait_for(&candidates[0], &selection));
        assert!(!selection.is_busy(&id));
        let first_deadline = selection.deferred_until(&id).unwrap();
        *scheduler.0.lock().unwrap() = delegate(vec![delay("acct_a", 10000)]);
        let selected = select(1, &mut selection).await.unwrap().unwrap();
        assert_eq!(selected.candidate().account.id(), &account_id("acct_b"));
        let updated = selection.deferred_until(&id).unwrap();
        assert!(updated >= first_deadline + std::time::Duration::from_secs(5));
        *scheduler.0.lock().unwrap() = delegate(vec![]);
        assert_eq!(
            select(1, &mut selection)
                .await
                .unwrap()
                .unwrap()
                .candidate()
                .account
                .id(),
            &account_id("acct_b")
        );
        assert_eq!(selection.deferred_until(&id).unwrap(), updated);
        *scheduler.0.lock().unwrap() = AccountScheduleDecision::Pick(id.clone());
        assert!(matches!(
            select(1, &mut selection).await,
            Err(AccountPolicyError::Fault)
        ));
        assert_eq!(
            select(2, &mut selection)
                .await
                .unwrap()
                .unwrap()
                .candidate()
                .account
                .id(),
            &id
        );
        assert!(
            candidates
                .iter()
                .all(|c| selection.deferred_until(c.account.id()).is_none())
        );
        assert!(matches!(
            select(1, &mut selection).await,
            Err(AccountPolicyError::Fault)
        ));
    });
}

#[test]
fn mixed_rules_limit_selection_and_waiting_without_clearing_prior_delays() {
    let candidates = [
        candidate("acct_a"),
        candidate("acct_b"),
        candidate("acct_c"),
        candidate("acct_d"),
    ];
    let scheduler = Arc::new(Scheduler(
        delegate(vec![
            exclude("acct_a"),
            delay("acct_b", 5000),
            score("acct_d", 100),
        ])
        .into(),
    ));
    let request = policy_with_scheduler(scheduler.clone());
    let mut selection = context();
    let chosen = evaluate(&request, &candidates, &mut selection, Default::default())
        .unwrap()
        .unwrap();
    assert_eq!(chosen.candidate().account.id(), &account_id("acct_d"));
    assert!(!chosen.is_policy_choice());
    let selector = gateway_core::account::AccountSelector;
    assert!(!selector.can_wait_for(&candidates[0], &selection));
    assert!(selector.can_wait_for(&candidates[1], &selection));
    let deadline = selection.deferred_until(&account_id("acct_b")).unwrap();

    *scheduler.0.lock().unwrap() = delegate(vec![score("acct_b", 100)]);
    selection.preferred_account = None;
    let chosen = evaluate(&request, &candidates, &mut selection, Default::default())
        .unwrap()
        .unwrap();
    assert_eq!(chosen.candidate().account.id(), &account_id("acct_c"));

    *scheduler.0.lock().unwrap() = delegate(vec![exclude("acct_b")]);
    let chosen = evaluate(&request, &candidates, &mut context(), Default::default())
        .unwrap()
        .unwrap();
    assert_eq!(chosen.candidate().account.id(), &account_id("acct_a"));

    *scheduler.0.lock().unwrap() = delegate(vec![]);
    let mut next = context();
    evaluate(&request, &candidates, &mut next, Default::default()).unwrap();
    assert_eq!(
        next.deferred_until(&account_id("acct_b")).unwrap(),
        deadline
    );
    assert!(next.excluded_accounts.is_empty());
}

#[test]
fn scoring_preserves_affinity_then_precedes_weight_and_breaks_ties_with_native_rotation() {
    let mut candidates = [
        candidate("acct_a"),
        candidate("acct_b"),
        candidate("acct_c"),
    ];
    for candidate in &mut candidates[1..] {
        candidate.account = candidate
            .account
            .clone()
            .with_scheduling(None, AccountWeight::new(10).unwrap());
    }
    let request = policy_decision(delegate(vec![score("acct_b", 100), score("acct_c", 100)]));
    let mut selection = context();
    selection.policy = AccountSelectionPolicy::new(RotationStrategy::RoundRobin, NonZeroU32::MIN);
    selection.round_robin_cursor = 1;
    let chosen = evaluate(&request, &candidates, &mut selection, Default::default())
        .unwrap()
        .unwrap();
    assert_eq!(chosen.candidate().account.id(), &account_id("acct_a"));
    assert_eq!(chosen.preferred(), PreferredAccountSelection::Hit);

    selection.preferred_account = None;
    let chosen = evaluate(&request, &candidates, &mut selection, Default::default())
        .unwrap()
        .unwrap();
    assert_eq!(chosen.candidate().account.id(), &account_id("acct_c"));
    assert!(!chosen.is_policy_choice());

    selection.preferred_account = Some(account_id("acct_c"));
    selection.preferred_account_overrides_weight = false;
    let chosen = evaluate(&request, &candidates, &mut selection, Default::default())
        .unwrap()
        .unwrap();
    assert_eq!(chosen.candidate().account.id(), &account_id("acct_c"));
    assert_eq!(chosen.preferred(), PreferredAccountSelection::Hit);

    selection.preferred_account = None;
    for rules in [
        vec![score("acct_b", 0)],
        vec![score("acct_b", 50), score("acct_a", 50)],
        vec![],
    ] {
        let request = policy_decision(delegate(rules));
        let chosen = evaluate(&request, &candidates, &mut selection, Default::default())
            .unwrap()
            .unwrap();
        assert_eq!(chosen.candidate().account.id(), &account_id("acct_a"));
    }
}

#[test]
fn all_delayed_candidates_skip_repeated_calls_and_do_not_block_other_providers() {
    let candidates = [candidate("acct_a")];
    let other = [candidate_for("acct_a", "xai")];
    let scheduler = Arc::new(Scheduler(delegate(vec![delay("acct_a", 5000)]).into()));
    let request = policy_with_scheduler(scheduler.clone());
    let mut selection = context();
    assert!(
        evaluate(&request, &candidates, &mut selection, Default::default())
            .unwrap()
            .is_none()
    );
    let deadline = selection.deferred_until(&account_id("acct_a")).unwrap();

    *scheduler.0.lock().unwrap() = AccountScheduleDecision::Reject;
    assert!(
        evaluate(&request, &candidates, &mut selection, Default::default())
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        evaluate(&request, &other, &mut selection, Default::default()),
        Err(AccountPolicyError::Rejected)
    ));
    assert!(
        candidates
            .iter()
            .all(|c| selection.deferred_until(c.account.id()).is_none())
    );
    *scheduler.0.lock().unwrap() = delegate(vec![]);
    assert!(
        evaluate(&request, &other, &mut selection, Default::default())
            .unwrap()
            .is_some()
    );
    assert!(
        evaluate(&request, &candidates, &mut selection, Default::default())
            .unwrap()
            .is_none()
    );
    assert_eq!(
        selection.deferred_until(&account_id("acct_a")).unwrap(),
        deadline
    );
}

#[test]
fn invalid_rules_leave_both_current_and_future_selections_unchanged() {
    let candidates = [
        candidate("acct_a"),
        candidate("acct_b"),
        candidate("acct_c"),
        candidate("acct_d"),
        candidate("acct_e"),
    ];
    for invalid in [
        exclude("acct_a"),
        delay("acct_a", 1000),
        delay("acct_b", 1000),
        exclude("acct_b"),
        delay("acct_c", 1000),
        exclude("acct_unknown"),
        score("acct_a", 0),
        score("acct_b", 1),
        score("acct_c", 100),
        score("acct_d", 2),
        score("acct_e", 101),
        score("acct_unknown", 10),
    ] {
        let scheduler = Arc::new(Scheduler(
            delegate(vec![
                exclude("acct_a"),
                delay("acct_b", 5000),
                score("acct_d", 1),
                invalid,
            ])
            .into(),
        ));
        let request = policy_with_scheduler(scheduler.clone());
        let mut selection = context();
        selection.excluded_accounts.insert(account_id("acct_c"));
        let result = evaluate(&request, &candidates, &mut selection, Default::default());
        assert!(matches!(result, Err(AccountPolicyError::Fault)));
        assert_eq!(
            selection.excluded_accounts,
            BTreeSet::from([account_id("acct_c")])
        );
        assert!(
            candidates
                .iter()
                .all(|c| selection.deferred_until(c.account.id()).is_none())
        );

        *scheduler.0.lock().unwrap() = AccountScheduleDecision::Pick(account_id("acct_b"));
        assert!(
            evaluate(&request, &candidates, &mut context(), Default::default())
                .unwrap()
                .is_some()
        );
    }
}

#[test]
fn only_explicit_picks_can_override_follow_only_and_never_a_pinned_account() {
    let candidates = [candidate("acct_a"), candidate("acct_b")];
    let target = candidates[0].account.id();
    let follow = AccountScheduleOwnership {
        bound_account: Some(target),
        follow_only: true,
        pinned_account: None,
    };
    let filter = policy_decision(delegate(vec![exclude("acct_a")]));
    assert!(matches!(
        evaluate(&filter, &candidates, &mut context(), follow),
        Err(AccountPolicyError::Filtered)
    ));
    let pick = policy(Some("acct_b"));
    let selected = evaluate(&pick, &candidates, &mut context(), follow)
        .unwrap()
        .unwrap();
    assert_eq!(selected.candidate().account.id(), &account_id("acct_b"));
    let pinned = AccountScheduleOwnership {
        pinned_account: Some(target),
        ..follow
    };
    assert!(matches!(
        evaluate(&pick, &candidates, &mut context(), pinned),
        Err(AccountPolicyError::Fault)
    ));
}

#[test]
fn filtered_delegation_preserves_native_weights_and_affinity_on_remaining_accounts() {
    block_on(async {
        let mut candidates = [
            candidate("acct_a"),
            candidate("acct_b"),
            candidate("acct_c"),
        ];
        candidates[1].account = candidates[1]
            .account
            .clone()
            .with_scheduling(None, AccountWeight::new(10).unwrap());
        let policy = policy_decision(delegate(vec![exclude("acct_a")]));
        for strategy in [RotationStrategy::Smart, RotationStrategy::RoundRobin] {
            let mut context = context();
            context.policy = AccountSelectionPolicy::new(strategy, NonZeroU32::new(2).unwrap());
            let selected = policy
                .select_account(
                    NonZeroU32::MIN,
                    &ProviderKind::new("openai").unwrap(),
                    None,
                    &candidates,
                    &mut context,
                    Default::default(),
                )
                .await
                .unwrap()
                .unwrap();
            assert_eq!(selected.candidate().account.id(), &account_id("acct_c"));
            assert!(!selected.is_policy_choice());
            assert_eq!(
                gateway_core::account::AccountSelector.wait_candidates(&candidates, &context),
                [account_id("acct_c"), account_id("acct_b")]
            );
            assert_eq!(
                gateway_core::account::AccountSelector
                    .select(&candidates, &context)
                    .unwrap()
                    .candidate()
                    .account
                    .id(),
                &account_id("acct_c")
            );
        }
    });
}

#[test]
fn filtered_delegation_covers_busy_candidates_and_does_not_persist_between_selections() {
    block_on(async {
        let mut candidates = [candidate("acct_a"), candidate("acct_b")];
        candidates[0].signals.in_flight = 2;
        let mut selection = context();
        selection.mark_busy(account_id("acct_b"));
        let filtered = policy_decision(delegate(vec![exclude("acct_a")]));
        assert!(
            filtered
                .select_account(
                    NonZeroU32::MIN,
                    &ProviderKind::new("openai").unwrap(),
                    None,
                    &candidates,
                    &mut selection,
                    Default::default(),
                )
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            gateway_core::account::AccountSelector.wait_candidates(&candidates, &selection),
            [account_id("acct_b")]
        );
        candidates[0].signals.in_flight = 0;
        let recovered = policy(None)
            .select_account(
                NonZeroU32::MIN,
                &ProviderKind::new("openai").unwrap(),
                None,
                &candidates,
                &mut context(),
                Default::default(),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(recovered.candidate().account.id(), &account_id("acct_a"));
    });
}

#[test]
fn filtering_all_candidates_is_terminal_even_when_the_only_candidate_is_busy_or_pinned() {
    block_on(async {
        for busy in [false, true] {
            let candidates = [candidate("acct_a"), candidate("acct_b")];
            let mut context = context();
            context.excluded_accounts.insert(account_id("acct_b"));
            if busy {
                context.mark_busy(account_id("acct_a"));
            }
            let result = policy_decision(delegate(vec![exclude("acct_a")]))
                .select_account(
                    NonZeroU32::MIN,
                    &ProviderKind::new("openai").unwrap(),
                    None,
                    &candidates,
                    &mut context,
                    Default::default(),
                )
                .await;
            assert!(matches!(result, Err(AccountPolicyError::Filtered)));
        }
    });
}

#[test]
fn filtering_ids_outside_the_host_candidate_pool_is_a_policy_fault() {
    block_on(async {
        let candidates = [candidate("acct_a"), candidate("acct_b")];
        for id in ["acct_b", "acct_unknown"] {
            let mut context = context();
            context.excluded_accounts.insert(account_id("acct_b"));
            let result = policy_decision(delegate(vec![exclude(id)]))
                .select_account(
                    NonZeroU32::MIN,
                    &ProviderKind::new("openai").unwrap(),
                    None,
                    &candidates,
                    &mut context,
                    Default::default(),
                )
                .await;
            assert!(matches!(result, Err(AccountPolicyError::Fault)));
        }
    });
}

#[test]
fn busy_candidates_cannot_be_picked() {
    block_on(async {
        let candidates = [candidate("acct_a"), candidate("acct_b")];
        let mut context = context();
        context.mark_busy(account_id("acct_a"));
        let result = policy(Some("acct_a"))
            .select_account(
                NonZeroU32::MIN,
                &ProviderKind::new("openai").unwrap(),
                None,
                &candidates,
                &mut context,
                Default::default(),
            )
            .await;
        assert!(matches!(result, Err(AccountPolicyError::Fault)));
    });
}
