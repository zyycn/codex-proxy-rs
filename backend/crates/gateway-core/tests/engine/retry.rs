//! 独立验证流失败时的发送、交付与预算边界

#[path = "../../src/engine/retry.rs"]
mod implementation;

use std::num::NonZeroU32;
use std::time::Duration;

use gateway_core::{
    engine::{AttemptTransport, ClientReplayTrigger, ContinuationAttempt},
    error::{self, ProviderError, ProviderErrorKind, TransientRetryPolicy},
    upstream::UpstreamSendState,
};
use implementation::{RetryBudget, StreamFailure, StreamRetry};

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
        routing_attempts_left: 1,
        can_rotate_account: true,
        credential_recovery_attempted: false,
        transient_retries: 0,
        client_retry_failed: false,
        max_retry_after: Duration::from_secs(5),
        connection_exhausted: false,
        remaining_openings: 2,
        connection_delay: Some(Duration::from_millis(500)),
    }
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
    budget.routing_attempts_left = 0;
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
            NonZeroU32::MIN,
            Duration::ZERO,
            Duration::ZERO,
            Duration::ZERO,
            TransientRetryPolicy::RetryThenRotateAccount,
        )
        .with_retry_after(delay);
    budget.can_rotate_account = false;
    assert_eq!(
        failure.plan(&rejection, &budget).action(),
        Some(StreamRetry::Transient(delay))
    );
    budget.max_retry_after = Duration::ZERO;
    let plan = failure.plan(&rejection, &budget);
    assert!(plan.retry_after_exceeded);
    assert!(!plan.suppress_transient);
    assert_eq!(plan.action(), None);
    budget.can_rotate_account = true;
    assert_eq!(
        failure.plan(&rejection, &budget).action(),
        Some(StreamRetry::ExcludeAccount)
    );
}
