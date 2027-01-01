//! 独立验证准备失败和流失败时的发送、交付与预算边界

#[path = "../../src/engine/retry.rs"]
mod implementation;

use std::time::Duration;

use gateway_core::{
    account::ProviderAccountId,
    engine::{AttemptTransport, ClientReplayTrigger, ContinuationAttempt},
    error::{self, ProviderError, ProviderErrorKind, RetryAfterLimitPolicy, TransientRetryPolicy},
    settings::OverloadWaitAction,
    upstream::UpstreamSendState,
};
use implementation::{
    PrepareFailure, PrepareRetry, RetryBudget, RoutingBudget, StreamFailure, StreamRetry,
};

fn failure(send: UpstreamSendState) -> StreamFailure {
    StreamFailure {
        attempt_send: send,
        request_send: send,
        delivery_allows_replay: true,
        external_effect: false,
        required_account: false,
        continuation: ContinuationAttempt::None,
        has_session_state: false,
        connection_rotation_reserved: false,
    }
}

fn budget() -> RetryBudget {
    RetryBudget {
        routing: RoutingBudget {
            attempts_left: 1,
            can_rotate_account: true,
        },
        credential_recovery_attempted: false,
        max_same_account_retries: 3,
        transient_retries: 0,
        client_retry_failed: false,
        max_retry_after: Duration::from_secs(5),
        overload_wait_action: OverloadWaitAction::SwitchAccount,
        configured_backoff: None,
        connection_exhausted: false,
        remaining_openings: 2,
        connection_delay: Some(Duration::from_millis(500)),
    }
}

#[test]
fn empty_selection_cannot_move_to_another_provider_after_an_earlier_send() {
    let error = ProviderError::new(
        ProviderErrorKind::NoEligibleAccount,
        UpstreamSendState::NotSent,
    );
    let mut failure = PrepareFailure {
        request_send: UpstreamSendState::NotSent,
        delivery_allows_replay: true,
        required_account: false,
        continuation: ContinuationAttempt::None,
        session_owner: None,
        connection_rotation: false,
        unreachable_proxy: false,
        connection_exhausted: false,
        next_candidate: Some(1),
    };
    let budget = budget().routing;
    assert_eq!(
        failure.plan(&error, &budget).retry,
        Some(PrepareRetry::NextCandidate(1))
    );
    for send in [UpstreamSendState::Ambiguous, UpstreamSendState::Sent] {
        failure.request_send = send;
        let plan = failure.plan(&error, &budget);
        assert_eq!(plan.retry, None);
        assert!(plan.selection_failed);
        assert!(!plan.report_provider_failure);
    }
}

#[test]
fn preparation_recovery_requires_an_unsent_failure_and_an_open_replay_window() {
    use UpstreamSendState::{Ambiguous, NotSent, Sent};
    let account = ProviderAccountId::new("acct_owner").unwrap();
    let mut failure = PrepareFailure {
        request_send: NotSent,
        delivery_allows_replay: true,
        required_account: false,
        continuation: ContinuationAttempt::Native,
        session_owner: Some(&account),
        connection_rotation: false,
        unreachable_proxy: false,
        connection_exhausted: false,
        next_candidate: Some(1),
    };
    let mut budget = budget().routing;
    let error = ProviderError::new(ProviderErrorKind::NoEligibleAccount, NotSent);
    assert!(matches!(
        failure.plan(&error, &budget).retry,
        Some(PrepareRetry::Continuation { .. })
    ));
    for send in [Ambiguous, Sent] {
        let sent = ProviderError::new(ProviderErrorKind::NoEligibleAccount, send);
        assert_eq!(failure.plan(&sent, &budget).retry, None);
    }
    budget.attempts_left = 0;
    assert_eq!(failure.plan(&error, &budget).retry, None);
    failure.continuation = ContinuationAttempt::None;
    assert_eq!(failure.plan(&error, &budget).retry, None);
    budget.attempts_left = 1;
    failure.delivery_allows_replay = false;
    assert_eq!(failure.plan(&error, &budget).retry, None);
    failure.connection_rotation = true;
    assert_eq!(failure.plan(&error, &budget).retry, None);
    failure.delivery_allows_replay = true;
    assert_eq!(
        failure.plan(&error, &budget).retry,
        Some(PrepareRetry::ConnectionFallback)
    );
    failure.request_send = Ambiguous;
    assert_eq!(failure.plan(&error, &budget).retry, None);
}

#[test]
fn uncertain_send_only_allows_explicit_transport_recovery_before_output_or_effects() {
    let send = UpstreamSendState::Ambiguous;
    let error = ProviderError::new(ProviderErrorKind::Transport, send)
        .with_pre_delivery_retry()
        .with_replay_safe();
    let mut failure = failure(send);
    let mut budget = budget();
    let plan = failure.plan(&error, &budget);
    assert!(!plan.replay_safe);
    assert!(!plan.explicit_rotation);
    assert_eq!(plan.action(), None);

    let recovery = error.with_pre_delivery_transport_fallback();
    budget.routing.attempts_left = 0;
    assert_eq!(
        failure.plan(&recovery, &budget).action(),
        Some(StreamRetry::Transport {
            transport: AttemptTransport::Fallback,
            delay: Duration::ZERO,
            reserve_rotation: false,
        })
    );
    failure.external_effect = true;
    assert_eq!(failure.plan(&recovery, &budget).action(), None);
    failure.external_effect = false;
    failure.delivery_allows_replay = false;
    assert_eq!(failure.plan(&recovery, &budget).action(), None);
}

#[test]
fn connection_recovery_depends_on_the_request_watermark_and_reserved_openings() {
    let mut failure = failure(UpstreamSendState::NotSent);
    let error = ProviderError::new(ProviderErrorKind::Transport, failure.attempt_send)
        .with_connection_retry(AttemptTransport::Default);
    let budget = budget();
    assert_eq!(
        failure.plan(&error, &budget).action(),
        Some(StreamRetry::Transport {
            transport: AttemptTransport::Default,
            delay: Duration::from_millis(500),
            reserve_rotation: true,
        })
    );
    failure.connection_rotation_reserved = true;
    assert_eq!(
        failure.plan(&error, &budget).action(),
        Some(StreamRetry::ConnectionRotation {
            transport: AttemptTransport::Default,
            delay: Duration::from_millis(500),
        })
    );
    failure.request_send = UpstreamSendState::Sent;
    let plan = failure.plan(&error, &budget);
    assert!(!plan.connection_requested);
    assert!(plan.ordinary);
    assert_eq!(plan.action(), Some(StreamRetry::ExcludeAccount));
}

#[test]
fn retry_after_limit_and_account_budget_apply_to_different_actions() {
    let failure = failure(UpstreamSendState::Sent);
    let mut budget = budget();
    let delay = budget.max_retry_after;
    let rejection = ProviderError::new(ProviderErrorKind::Unavailable, failure.attempt_send)
        .with_replay_safe()
        .with_transient_retry(
            Duration::ZERO,
            Duration::ZERO,
            Duration::ZERO,
            TransientRetryPolicy::RetryThenRotateAccount,
        )
        .with_retry_after(delay);
    budget.routing.can_rotate_account = false;
    assert_eq!(
        failure.plan(&rejection, &budget).action(),
        Some(StreamRetry::Transient(delay))
    );
    budget.max_retry_after = Duration::ZERO;
    let plan = failure.plan(&rejection, &budget);
    assert!(plan.retry_after_exceeded);
    assert!(!plan.suppress_transient);
    assert_eq!(plan.action(), None);
    budget.routing.can_rotate_account = true;
    assert_eq!(
        failure.plan(&rejection, &budget).action(),
        Some(StreamRetry::ExcludeAccount)
    );
}

#[test]
fn overload_actions_require_explicit_provider_opt_in_independent_of_error_kind() {
    let mut failure = failure(UpstreamSendState::Sent);
    let mut budget = budget();
    budget.overload_wait_action = OverloadWaitAction::RetrySameAccount;
    budget.configured_backoff = Some(Duration::from_secs(2));
    let rejection = |kind, policy, on_limit| {
        ProviderError::new(kind, UpstreamSendState::Sent)
            .with_replay_safe()
            .with_transient_retry_and_limit_policy(
                Duration::from_millis(500),
                Duration::from_secs(8),
                Duration::ZERO,
                policy,
                on_limit,
            )
    };
    let capacity = || {
        rejection(
            ProviderErrorKind::UpstreamCapacityUnavailable,
            TransientRetryPolicy::RetryThenRotateAccount,
            RetryAfterLimitPolicy::UseOverloadAction,
        )
    };
    let overload = || capacity().with_retry_after(Duration::from_secs(350));
    assert_eq!(
        failure.plan(&capacity(), &budget).action(),
        Some(StreamRetry::Transient(Duration::from_millis(500)))
    );
    assert_eq!(
        failure
            .plan(
                &capacity().with_retry_after(budget.max_retry_after),
                &budget
            )
            .action(),
        Some(StreamRetry::Transient(budget.max_retry_after))
    );
    assert_eq!(
        failure.plan(&overload(), &budget).action(),
        Some(StreamRetry::Transient(Duration::from_secs(2)))
    );
    let no_opt_in = ProviderError::new(
        ProviderErrorKind::UpstreamCapacityUnavailable,
        UpstreamSendState::Sent,
    )
    .with_replay_safe()
    .with_transient_retry(
        Duration::ZERO,
        Duration::ZERO,
        Duration::ZERO,
        TransientRetryPolicy::RetryThenRotateAccount,
    )
    .with_retry_after(Duration::from_secs(350));
    assert_eq!(
        failure.plan(&no_opt_in, &budget).action(),
        Some(StreamRetry::ExcludeAccount)
    );
    budget.overload_wait_action = OverloadWaitAction::ReturnError;
    assert_eq!(failure.plan(&overload(), &budget).action(), None);
    assert_eq!(
        failure
            .plan(&overload().with_same_account_retry_blocked(), &budget)
            .action(),
        None
    );
    assert_eq!(
        failure.plan(&no_opt_in, &budget).action(),
        Some(StreamRetry::ExcludeAccount)
    );
    assert_eq!(
        failure.plan(&capacity(), &budget).action(),
        Some(StreamRetry::Transient(Duration::from_millis(500)))
    );
    assert_eq!(
        failure
            .plan(
                &capacity().with_retry_after(budget.max_retry_after),
                &budget
            )
            .action(),
        Some(StreamRetry::Transient(budget.max_retry_after))
    );
    budget.overload_wait_action = OverloadWaitAction::RetrySameAccount;
    let opted_in = rejection(
        ProviderErrorKind::Unavailable,
        TransientRetryPolicy::RetryThenReturnError,
        RetryAfterLimitPolicy::UseOverloadAction,
    )
    .with_retry_after(Duration::from_secs(350));
    assert_eq!(
        failure.plan(&opted_in, &budget).action(),
        Some(StreamRetry::Transient(Duration::from_secs(2)))
    );
    assert_eq!(
        failure
            .plan(&overload().with_same_account_retry_blocked(), &budget)
            .action(),
        Some(StreamRetry::ExcludeAccount)
    );
    assert_eq!(
        failure
            .plan(&overload().with_retry_prohibited(), &budget)
            .action(),
        None
    );
    let server_error = rejection(
        ProviderErrorKind::Unavailable,
        TransientRetryPolicy::RetryThenReturnError,
        RetryAfterLimitPolicy::Exhaust,
    )
    .with_retry_after(Duration::from_secs(350));
    assert_eq!(failure.plan(&server_error, &budget).action(), None);
    failure.delivery_allows_replay = false;
    assert_eq!(failure.plan(&overload(), &budget).action(), None);
    failure.delivery_allows_replay = true;
    budget.max_same_account_retries = 0;
    assert_eq!(failure.plan(&opted_in, &budget).action(), None);
    assert_eq!(
        failure.plan(&overload(), &budget).action(),
        Some(StreamRetry::ExcludeAccount)
    );
    budget.routing.can_rotate_account = false;
    assert_eq!(failure.plan(&overload(), &budget).action(), None);
}
