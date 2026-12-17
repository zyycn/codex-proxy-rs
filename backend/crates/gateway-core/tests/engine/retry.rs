//! 独立验证准备失败和流失败时的发送、交付与预算边界

#[path = "../../src/engine/retry.rs"]
mod implementation;

use std::time::Duration;

use gateway_core::{
    account::ProviderAccountId,
    engine::{AttemptTransport, ClientReplayTrigger, ContinuationAttempt},
    error::{self, ProviderError, ProviderErrorKind, TransientRetryPolicy},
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
fn local_backoff_fallback_only_retries_exceeded_retry_after_when_enabled_and_allowed() {
    let failure = failure(UpstreamSendState::Sent);
    let mut budget = budget();
    budget.routing.can_rotate_account = false;
    budget.max_retry_after = Duration::from_secs(240);
    budget.max_same_account_retries = 3;

    let make_rejection = |retry_after: Duration, fallback: bool| {
        let mut rejection = ProviderError::new(
            ProviderErrorKind::UpstreamCapacityUnavailable,
            failure.attempt_send,
        )
        .with_replay_safe()
        .with_transient_retry(
            Duration::from_secs(3),
            Duration::from_secs(12),
            Duration::from_millis(250),
            TransientRetryPolicy::RetryThenRotateAccount,
        )
        .with_retry_after(retry_after);
        if fallback {
            rejection = rejection.with_transient_retry_local_backoff_on_retry_after_exceeded();
        }
        rejection
    };

    // 默认未启用超限回退时保持原有跳过行为
    let disabled_plan = failure.plan(&make_rejection(Duration::from_secs(358), false), &budget);
    assert!(disabled_plan.retry_after_exceeded);
    assert_eq!(disabled_plan.action(), None);

    // 启用超限回退后按本地指数退避重试，达到同账号上限后停止
    let fallback_rejection = make_rejection(Duration::from_secs(358), true);
    for (used, expected) in [
        (
            0,
            Some(StreamRetry::Transient(Duration::from_millis(3_250))),
        ),
        (
            1,
            Some(StreamRetry::Transient(Duration::from_millis(6_250))),
        ),
        (
            2,
            Some(StreamRetry::Transient(Duration::from_millis(12_250))),
        ),
        (3, None),
    ] {
        budget.transient_retries = used;
        let plan = failure.plan(&fallback_rejection, &budget);
        assert!(plan.retry_after_exceeded);
        assert_eq!(plan.action(), expected);
    }

    // 允许换号时，同账号预算耗尽后回落到换号
    budget.routing.can_rotate_account = true;
    budget.transient_retries = 3;
    assert_eq!(
        failure.plan(&fallback_rejection, &budget).action(),
        Some(StreamRetry::ExcludeAccount)
    );

    // Retry-After 未超过上限时仍严格遵守服务器建议，不改用本地退避
    budget.routing.can_rotate_account = false;
    budget.transient_retries = 0;
    let within_limit = make_rejection(Duration::from_secs(120), true);
    let within_plan = failure.plan(&within_limit, &budget);
    assert!(!within_plan.retry_after_exceeded);
    assert_eq!(
        within_plan.action(),
        Some(StreamRetry::Transient(Duration::from_secs(120)))
    );

    // 收到 NO_MORE_RETRY 时始终禁止同账号重试，即使开启了超限回退
    let blocked = fallback_rejection.with_same_account_retry_blocked();
    assert_eq!(failure.plan(&blocked, &budget).action(), None);
}
