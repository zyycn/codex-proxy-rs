//! 准备失败和流失败的恢复判定，不推进会话状态或执行等待

use std::time::Duration;

use super::{
    AttemptTransport, ClientReplayTrigger, ContinuationAttempt, OverloadWaitAction,
    ProviderAccountId, UpstreamSendState,
    error::{
        ContinuationRecoveryDisposition, PreDeliveryRetry, ProviderError, ProviderErrorKind,
        RetryAfterLimitPolicy, TransientRetryPolicy,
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

#[derive(Debug, PartialEq, Eq)]
pub(super) enum PrepareRetry {
    ConnectionFallback,
    Continuation {
        next: ContinuationAttempt,
        exclude: ProviderAccountId,
    },
    NextCandidate(usize),
}

pub(super) struct PreparePlan {
    pub(super) retry: Option<PrepareRetry>,
    pub(super) selection_failed: bool,
    pub(super) report_provider_failure: bool,
}

impl PrepareFailure<'_> {
    pub(super) fn plan(&self, error: &ProviderError, budget: &RoutingBudget) -> PreparePlan {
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
        let retry = if error.retry_is_prohibited()
            || !not_sent
            || self.request_send != UpstreamSendState::NotSent
            || !self.delivery_allows_replay
        {
            None
        } else if self.connection_rotation
            && !self.unreachable_proxy
            && !self.connection_exhausted
            && account_unavailable
        {
            Some(PrepareRetry::ConnectionFallback)
        } else if budget.attempts_left == 0 || !budget.can_rotate_account {
            None
        } else if self.continuation == ContinuationAttempt::Native
            && !self.required_account
            && let Some(exclude) = self.session_owner
        {
            // 排队超时只尝试迁移绑定，替代账号不得接收原生增量
            let next = if kind == ConcurrencyQueueTimeout
                && error.continuation_recovery_disposition()
                    == Some(ContinuationRecoveryDisposition::ClientReplayRequired)
            {
                Some(ContinuationAttempt::RotateForClientReplay(
                    ClientReplayTrigger::AccountQueueTimeout,
                ))
            } else {
                owner_unavailable.then_some(ContinuationAttempt::ReplayAny)
            };
            next.map(|next| PrepareRetry::Continuation {
                next,
                exclude: exclude.clone(),
            })
        } else if (account_unavailable || infrastructure_unavailable)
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
    pub(super) overload_wait_action: OverloadWaitAction,
    pub(super) configured_backoff: Option<Duration>,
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

/// 未超限时保留原退避规则，超限时仅接受 Provider 显式声明的策略
/// 原生续接预判与最终重试共用此判断，原始等待建议仍保留给客户端
pub(super) fn retry_after_limit_policy(
    error: &ProviderError,
    limit: Duration,
) -> Option<RetryAfterLimitPolicy> {
    if error.retry_after()? <= limit {
        return None;
    }
    Some(match error.pre_delivery_retry() {
        Some(PreDeliveryRetry::SameAccountTransientRetry { on_limit, .. }) => on_limit,
        _ => RetryAfterLimitPolicy::Exhaust,
    })
}

impl StreamFailure {
    pub(super) fn plan(&self, error: &ProviderError, budget: &RetryBudget) -> RetryPlan {
        let retry = error.pre_delivery_retry();
        let replay_safe = error.send_state() == UpstreamSendState::NotSent
            || (error.send_state() != UpstreamSendState::Ambiguous && error.replay_is_safe());
        let on_limit = retry_after_limit_policy(error, budget.max_retry_after);
        let retry_after_exceeded = on_limit.is_some();
        let can_repeat = self.delivery_allows_replay && !self.external_effect;
        // 直接返回也要阻止原生续接为客户端重放迁移账号绑定
        let return_overload_error = on_limit == Some(RetryAfterLimitPolicy::UseOverloadAction)
            && budget.overload_wait_action == OverloadWaitAction::ReturnError;
        let can_route = can_repeat
            && !return_overload_error
            && self.attempt_send != UpstreamSendState::Ambiguous
            && budget.routing.attempts_left > 0;
        let can_rotate_account = budget.routing.can_rotate_account;
        let unpinned = !self.required_account && self.continuation == ContinuationAttempt::None;
        // 精确连接上的瞬态退避也消耗同账号次数，不能走无等待的续接恢复
        let exact_transient = self.continuation == ContinuationAttempt::Native
            && error.continuation_recovery_disposition()
                == Some(ContinuationRecoveryDisposition::RetryExactConnection)
            && matches!(
                retry,
                Some(PreDeliveryRetry::SameAccountTransientRetry { .. })
            );
        let can_continue =
            can_route && replay_safe && !self.required_account && self.has_session_state;
        let continuation = if can_continue && !exact_transient {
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
                ..
            }) if (ordinary || (can_continue && exact_transient && retry_after_exceeded))
                && same_account_allowed
                && !suppress_transient
                && !error.retry_is_prohibited()
                && budget.transient_retries < budget.max_same_account_retries =>
            {
                match error.retry_after() {
                    Some(delay) => match on_limit {
                        Some(RetryAfterLimitPolicy::UseOverloadAction) => budget.configured_backoff,
                        Some(RetryAfterLimitPolicy::Exhaust) => None,
                        None => Some(delay),
                    },
                    None => {
                        let multiplier = 1_u32
                            .checked_shl(budget.transient_retries)
                            .unwrap_or(u32::MAX);
                        Some(
                            initial_delay
                                .saturating_mul(multiplier)
                                .min(max_delay)
                                .saturating_add(jitter),
                        )
                    }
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
                        ClientReplayTrigger::RetryAfterExceeded,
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
