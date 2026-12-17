//! 准备失败和流失败的恢复判定，不推进会话状态或执行等待

use std::time::Duration;

use super::{
    AttemptTransport, ClientReplayTrigger, ContinuationAttempt, ProviderAccountId,
    UpstreamSendState,
    error::{
        ContinuationRecoveryDisposition, PreDeliveryRetry, ProviderError, ProviderErrorKind,
        TransientRetryPolicy,
    },
};

pub(super) struct RoutingBudget {
    pub(super) attempts_left: u32,
    pub(super) can_rotate_account: bool,
}

pub(super) struct PrepareFailure<'a> {
    pub(super) request_send: UpstreamSendState,
    pub(super) delivery_allows_replay: bool,
    pub(super) required_account: bool,
    pub(super) continuation: ContinuationAttempt,
    pub(super) session_owner: Option<&'a ProviderAccountId>,
    pub(super) connection_rotation: bool,
    pub(super) unreachable_proxy: bool,
    pub(super) connection_exhausted: bool,
    pub(super) next_candidate: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PrepareRetry<'a> {
    ConnectionFallback,
    Continuation {
        next: ContinuationAttempt,
        exclude: &'a ProviderAccountId,
    },
    NextCandidate(usize),
}

pub(super) struct PreparePlan<'a> {
    pub(super) retry: Option<PrepareRetry<'a>>,
    pub(super) selection_failed: bool,
    pub(super) report_provider_failure: bool,
}

impl<'a> PrepareFailure<'a> {
    pub(super) fn plan(&self, error: &ProviderError, budget: &RoutingBudget) -> PreparePlan<'a> {
        use ProviderErrorKind::{
            AccountCapacityUnavailable, AccountPoolQuotaExhausted, ConcurrencyQueueFull,
            ConcurrencyQueueTimeout, NoEligibleAccount, ProviderInfrastructureUnavailable,
            QuotaExhausted, SessionPolicyRestricted,
        };

        let kind = error.kind();
        let owner_unavailable = matches!(
            kind,
            NoEligibleAccount
                | AccountCapacityUnavailable
                | QuotaExhausted
                | AccountPoolQuotaExhausted
        );
        let account_unavailable =
            owner_unavailable || matches!(kind, ConcurrencyQueueFull | ConcurrencyQueueTimeout);
        let selection_failed = account_unavailable || kind == SessionPolicyRestricted;
        let infrastructure_unavailable = kind == ProviderInfrastructureUnavailable;
        let not_sent = error.send_state() == UpstreamSendState::NotSent;

        // 准备失败不新占路由次数，跨 Provider 仍受请求发送水位和换号预算约束
        let retry = if error.retry_is_prohibited() {
            None
        } else if self.connection_rotation
            && !self.unreachable_proxy
            && !self.connection_exhausted
            && not_sent
            && account_unavailable
        {
            Some(PrepareRetry::ConnectionFallback)
        } else if self.request_send != UpstreamSendState::NotSent || !budget.can_rotate_account {
            None
        } else if self.continuation == ContinuationAttempt::Native
            && !self.required_account
            && self.delivery_allows_replay
            && let Some(exclude) = self.session_owner
        {
            // 排队超时只尝试迁移绑定，替代账号不得接收原生增量
            let next = if kind == ConcurrencyQueueTimeout
                && not_sent
                && error.continuation_recovery_disposition()
                    == Some(ContinuationRecoveryDisposition::ClientReplayRequired)
            {
                Some(ContinuationAttempt::RotateForClientReplay(
                    ClientReplayTrigger::AccountQueueTimeout,
                ))
            } else {
                owner_unavailable.then_some(ContinuationAttempt::ReplayAny)
            };
            next.map(|next| PrepareRetry::Continuation { next, exclude })
        } else if not_sent
            && (account_unavailable || infrastructure_unavailable)
            && matches!(
                self.continuation,
                ContinuationAttempt::None | ContinuationAttempt::ReplayAny
            )
        {
            self.next_candidate.map(PrepareRetry::NextCandidate)
        } else {
            None
        };
        PreparePlan {
            retry,
            selection_failed,
            report_provider_failure: !(not_sent
                && (selection_failed || infrastructure_unavailable)),
        }
    }
}

pub(super) struct StreamFailure {
    pub(super) attempt_send: UpstreamSendState,
    pub(super) request_send: UpstreamSendState,
    pub(super) delivery_allows_replay: bool,
    pub(super) external_effect: bool,
    pub(super) required_account: bool,
    pub(super) continuation: ContinuationAttempt,
    pub(super) has_session_state: bool,
    pub(super) connection_rotation_reserved: bool,
}

pub(super) struct RetryBudget {
    pub(super) routing: RoutingBudget,
    pub(super) credential_recovery_attempted: bool,
    pub(super) max_same_account_retries: u32,
    pub(super) transient_retries: u32,
    pub(super) client_retry_failed: bool,
    pub(super) max_retry_after: Duration,
    pub(super) connection_exhausted: bool,
    pub(super) remaining_openings: u32,
    pub(super) connection_delay: Option<Duration>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum StreamRetry {
    SameAccount,
    Transient(Duration),
    Transport {
        transport: AttemptTransport,
        delay: Duration,
        reserve_rotation: bool,
    },
    ConnectionRotation {
        transport: AttemptTransport,
        delay: Duration,
    },
    ExcludeAccount,
    Continuation,
}

// 各项资格也用于诊断，最终只执行一个动作
pub(super) struct RetryPlan {
    pub(super) continuation: Option<ContinuationAttempt>,
    pub(super) same_account: bool,
    pub(super) transient_delay: Option<Duration>,
    pub(super) transport: Option<(AttemptTransport, Duration)>,
    pub(super) rotate_connection: bool,
    pub(super) reserve_rotation: bool,
    pub(super) rotate_account: bool,
    pub(super) ordinary: bool,
    pub(super) explicit_rotation: bool,
    pub(super) connection_requested: bool,
    pub(super) retry_after_exceeded: bool,
    pub(super) suppress_transient: bool,
    pub(super) replay_safe: bool,
    prohibited: bool,
}

impl RetryPlan {
    pub(super) fn action(&self) -> Option<StreamRetry> {
        if self.prohibited {
            return None;
        }
        if self.same_account {
            return Some(StreamRetry::SameAccount);
        }
        if let Some(delay) = self.transient_delay {
            return Some(StreamRetry::Transient(delay));
        }
        if let Some((transport, delay)) = self.transport {
            return Some(if self.rotate_connection {
                StreamRetry::ConnectionRotation { transport, delay }
            } else {
                StreamRetry::Transport {
                    transport,
                    delay,
                    reserve_rotation: self.reserve_rotation,
                }
            });
        }
        if self.continuation.is_some() {
            return Some(StreamRetry::Continuation);
        }
        self.rotate_account.then_some(StreamRetry::ExcludeAccount)
    }
}

impl StreamFailure {
    pub(super) fn plan(&self, error: &ProviderError, budget: &RetryBudget) -> RetryPlan {
        let retry = error.pre_delivery_retry();
        let replay_safe = error.send_state() == UpstreamSendState::NotSent
            || (error.send_state() != UpstreamSendState::Ambiguous && error.replay_is_safe());
        let retry_after_exceeded = error
            .retry_after()
            .is_some_and(|delay| delay > budget.max_retry_after);
        let can_repeat = self.delivery_allows_replay && !self.external_effect;
        let can_route = can_repeat
            && self.attempt_send != UpstreamSendState::Ambiguous
            && budget.routing.attempts_left > 0;
        let can_rotate_account = budget.routing.can_rotate_account;
        let unpinned = !self.required_account && self.continuation == ContinuationAttempt::None;
        let continuation =
            if can_route && replay_safe && !self.required_account && self.has_session_state {
                self.continuation_retry(error, retry_after_exceeded, can_rotate_account)
            } else {
                None
            };

        // 只有整个请求仍未发送时才使用建连恢复窗口
        let connection_requested = self.request_send == UpstreamSendState::NotSent
            && self.continuation == ContinuationAttempt::None
            && error.allows_connection_rotation();
        let can_rotate_connection = connection_requested
            && !self.required_account
            && budget.routing.attempts_left > 0
            && can_rotate_account;
        let reserve_rotation = can_rotate_connection
            && !self.connection_rotation_reserved
            && budget.remaining_openings >= 2;
        let same_account_allowed = !error.same_account_retry_blocked();
        // Provider 的同账号传输恢复有独立预算，允许发送结果不明，但不提供安全重放证明
        let transport = if can_repeat && same_account_allowed && !budget.connection_exhausted {
            match retry {
                Some(PreDeliveryRetry::SameAccountConnectionRetry { transport })
                    if self.attempt_send == UpstreamSendState::NotSent
                        && self.request_send == UpstreamSendState::NotSent
                        && self.continuation == ContinuationAttempt::None =>
                {
                    budget.connection_delay.map(|delay| (transport, delay))
                }
                Some(PreDeliveryRetry::SameAccountTransportRetry { retry_index, delay })
                    if !retry_after_exceeded =>
                {
                    Some((AttemptTransport::Retry(retry_index), delay))
                }
                Some(PreDeliveryRetry::SameAccountTransportFallback) if !retry_after_exceeded => {
                    Some((
                        AttemptTransport::Fallback,
                        error.retry_after().unwrap_or_default(),
                    ))
                }
                _ => None,
            }
        } else {
            None
        };
        let rotate_connection =
            transport.is_some() && can_rotate_connection && self.connection_rotation_reserved;

        let ordinary = can_route
            && unpinned
            && replay_safe
            && !budget.connection_exhausted
            && !connection_requested;
        let explicit_rotation =
            can_route && unpinned && matches!(retry, Some(PreDeliveryRetry::AccountRotation));
        let return_error = is_return_error_retry(error);
        let suppress_transient = return_error && budget.client_retry_failed;
        let transient_delay = match retry {
            Some(PreDeliveryRetry::SameAccountTransientRetry {
                initial_delay,
                max_delay,
                jitter,
                fallback_to_local_backoff_on_retry_after_exceeded,
                ..
            }) if ordinary
                && same_account_allowed
                && !suppress_transient
                && (!retry_after_exceeded || fallback_to_local_backoff_on_retry_after_exceeded)
                && budget.transient_retries < budget.max_same_account_retries =>
            {
                let local_backoff = || {
                    let multiplier = 1_u32
                        .checked_shl(budget.transient_retries)
                        .unwrap_or(u32::MAX);
                    initial_delay
                        .saturating_mul(multiplier)
                        .min(max_delay)
                        .saturating_add(jitter)
                };
                if retry_after_exceeded {
                    // 仅在 Provider 显式启用超限回退时改用本地退避，不修改原始 retry_after 观测
                    Some(local_backoff())
                } else {
                    // 服务器建议优先，不截断或追加抖动
                    Some(error.retry_after().unwrap_or_else(local_backoff))
                }
            }
            _ => None,
        };
        let same_account = can_route
            && replay_safe
            && same_account_allowed
            && error.retries_same_account()
            && !budget.credential_recovery_attempted;
        // 同账号退避不消耗换号预算，耗尽后也须尊重 Provider 指定的返回错误策略
        let rotate_account = continuation.is_none()
            && !same_account
            && transient_delay.is_none()
            && !return_error
            && transport.is_none()
            && (ordinary || explicit_rotation)
            && can_rotate_account;
        RetryPlan {
            continuation,
            same_account,
            transient_delay,
            transport,
            rotate_connection,
            reserve_rotation,
            rotate_account,
            ordinary,
            explicit_rotation,
            connection_requested,
            retry_after_exceeded,
            suppress_transient,
            replay_safe,
            prohibited: error.retry_is_prohibited(),
        }
    }

    fn continuation_retry(
        &self,
        error: &ProviderError,
        retry_after_exceeded: bool,
        can_rotate: bool,
    ) -> Option<ContinuationAttempt> {
        use ContinuationRecoveryDisposition::{
            ClientReplayRequired, ProviderReplayAllowed, RetryExactConnection,
        };
        match self.continuation {
            ContinuationAttempt::Native => match error.continuation_recovery_disposition() {
                Some(ClientReplayRequired)
                    if matches!(
                        error.pre_delivery_retry(),
                        Some(PreDeliveryRetry::SameAccountTransientRetry {
                            policy: TransientRetryPolicy::RetryThenRotateAccount,
                            ..
                        })
                    ) && retry_after_exceeded
                        && !error.retry_is_prohibited()
                        && can_rotate =>
                {
                    Some(ContinuationAttempt::RotateForClientReplay(
                        ClientReplayTrigger::UpstreamCapacity,
                    ))
                }
                Some(RetryExactConnection) => Some(ContinuationAttempt::Native),
                Some(ProviderReplayAllowed) => Some(ContinuationAttempt::ReplayOwner),
                Some(ClientReplayRequired) | None => None,
            },
            ContinuationAttempt::ReplayOwner | ContinuationAttempt::ReplayAny
                if can_rotate
                    && !matches!(
                        error.continuation_recovery_disposition(),
                        Some(RetryExactConnection | ClientReplayRequired)
                    ) =>
            {
                Some(ContinuationAttempt::ReplayAny)
            }
            _ => None,
        }
    }
}

pub(super) fn is_return_error_retry(error: &ProviderError) -> bool {
    matches!(
        error.pre_delivery_retry(),
        Some(PreDeliveryRetry::SameAccountTransientRetry {
            policy: TransientRetryPolicy::RetryThenReturnError,
            ..
        })
    )
}
