//! AttemptContext 驱动的 Codex 账号选择与 Redis lease port

use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use super::api_key::ApiKeyProtocol;
use crate::transport::protocol::responses::WebSocketRequirement;
use gateway_core::account::CredentialRevision;
use gateway_core::error::ErrorSource;

use gateway_core::account::{
    AccountAffinity, AccountCandidate, AccountCapacitySnapshot, AccountCooldown,
    AccountCooldownKind, AccountErrorReason, AccountFeedbackStats, AccountModelAccessMode,
    AccountQuotaSignals, AccountRuntimeSignals, AccountSchedulingBlocker, AccountSelection,
    AccountSelectionContext, AccountSelectionPolicy, AccountSelector, AccountStatus,
    CredentialState, PreferredAccountSelection, ProviderAccount, ProviderAccountId, QuotaEvidence,
    QuotaState, RotationStrategy,
};
use gateway_core::concurrency::{
    CapacityWait, ConcurrencyQueuePolicy, ConcurrencyWaitQueue, QueueRejection, WaitPriority,
};
use gateway_core::engine::{
    AttemptContext, ClientReplayTrigger, ContinuationAttempt,
    policy::{AccountPolicyError, AccountScheduleOwnership},
};
use gateway_core::provider_ports::{
    ProviderAccountAdmission, ProviderConcurrencyPool, ProviderCooldownPort, ProviderCooldownScope,
    ProviderLeaseAcquisition, ProviderLeaseGuard, ProviderLeasePort, ProviderLeaseRequest,
    ProviderRefreshLeaseRequest, ProviderSchedulingLeaseRequest, ProviderScopedCooldown,
    ProviderSessionAffinityKey, ProviderSessionAffinityPort, ProviderSessionBinding,
    ProviderSessionClaim, ProviderSessionExclusionPort, ProviderSessionExclusions,
    ProviderStoreError,
};
use gateway_core::routing::{ProviderKind, UpstreamModelId};
use gateway_protocol::request::Daybreak;
use secrecy::ExposeSecret;
use thiserror::Error;
use url::Url;

use super::affinity::CodexSessionAffinity;
use super::catalog::{CatalogContent, CodexCredentialCatalogService};
use super::codec::{CodexRuntimeAuthentication, CodexRuntimeCredential};
use super::cookie::CodexCookiePolicy;
use super::eligibility::{CodexSelectionModel, NativeProtocol};
use super::quota::CodexCredentialQuotaService;
use super::recovery_feedback::RecoveryFeedback;
use super::refresh::refresh_recovery_deadline;
use super::repository::{CodexCredentialRepository, CookieDataUpdate, CredentialRepositoryError};
use super::scheduling_projection::{SchedulingProjectionCache, SchedulingProjectionKey};
use super::types::{
    CODEX_AUTHENTICATION_KIND_OAUTH, CodexCookie, CodexCookieCaptureOutcome, RuntimeCodexCookie,
};

// 绑定失败会阻止发送，预算容纳短暂调度抖动；可丢失的策略排除记录保持独立预算
const SESSION_AFFINITY_TIMEOUT: Duration = Duration::from_millis(500);
const CYBER_POLICY_TIMEOUT: Duration = Duration::from_millis(100);
const CYBER_POLICY_SESSION_TTL: Duration = Duration::from_secs(60 * 60);
const PLANNED_RESET_LOOKUP_TIMEOUT: Duration = Duration::from_millis(50);
const MAX_ACCOUNT_SNAPSHOT_RETRIES: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexAccountFailure {
    /// Access token 已被上游明确判定为过期或失效
    CredentialExpired,
    /// 账号需要完成身份验证后才能继续使用
    IdentityVerificationRequired,
    /// 账号、workspace 或 organization 已被封禁或停用
    Banned,
    /// 账号信用额度已耗尽
    QuotaExhausted,
    /// 当前凭据被上游支出上限拒绝，其他凭据的归属未知
    SpendLimitExceeded,
    /// 当前用量窗口已耗尽；到重置时间后可自动恢复
    UsageLimitExhausted {
        /// 上游返回的窗口绝对重置时刻
        reset_at: Option<SystemTime>,
        /// 上游明确指出的通用窗口时长
        window_minutes: Option<u16>,
    },
    /// 账号触发临时用量限制
    RateLimited {
        /// 上游明确返回的最短冷却时长
        retry_after: Option<Duration>,
    },
    /// Cloudflare challenge 要求账号进入递增冷却
    CloudflareChallenge {
        /// 上游明确返回的最短冷却时长
        retry_after: Option<Duration>,
    },
    /// Cloudflare 对当前上游路径返回空 404
    CloudflarePathBlocked,
}

#[derive(Debug, Clone, Copy)]
enum CookieRecovery {
    ExpireAt(SystemTime),
    Clear,
}

pub struct SelectCodexCredential<'a> {
    pub protocol: &'a str,
    pub upstream_model: &'a str,
    pub request_url: &'a Url,
    pub attempt: &'a AttemptContext,
    pub session_affinity_key: Option<&'a ProviderSessionAffinityKey>,
}

pub(crate) struct SelectCodexProviderEndpointCredential<'a> {
    pub request_url: &'a Url,
    pub attempt: &'a AttemptContext,
    pub session_affinity: Option<&'a CodexSessionAffinity>,
    pub model: CodexSelectionModel<'a>,
}

pub(crate) struct GenerationConstraints<'a> {
    pub cyber_policy_session_key: Option<&'a ProviderSessionAffinityKey>,
    pub session_affinity: Option<&'a CodexSessionAffinity>,
    pub websocket_requirement: WebSocketRequirement,
    pub guardian: bool,
    pub daybreak: Option<Daybreak>,
}

struct CredentialSelectionInput<'a> {
    daybreak: Option<Daybreak>,
    native_protocol: NativeProtocol,
    managed_upstream: bool,
    websocket_requirement: WebSocketRequirement,
    request_url: &'a Url,
    attempt: &'a AttemptContext,
    session_affinity_key: Option<&'a ProviderSessionAffinityKey>,
    session_affinity_observation: Option<&'a CodexSessionAffinity>,
    /// Codex Guardian 自动审批请求；仅在配置独立额度时使用审批容量池
    guardian: bool,
}

#[derive(Clone)]
pub(crate) struct CodexCyberPolicyScope {
    key: ProviderSessionAffinityKey,
    state: Option<ProviderSessionExclusions>,
}

pub struct CodexCredentialSelector {
    waiting: ConcurrencyWaitQueue<ProviderAccountId>,
    reserved_waiting: ConcurrencyWaitQueue<ProviderAccountId>,
    provider_kind: ProviderKind,
    repository: CodexCredentialRepository,
    leases: Arc<dyn ProviderLeasePort>,
    session_affinity: Arc<dyn ProviderSessionAffinityPort>,
    session_exclusions: Arc<dyn ProviderSessionExclusionPort>,
    quota: Arc<CodexCredentialQuotaService>,
    catalog: Arc<CodexCredentialCatalogService>,
    cooldowns: Arc<dyn ProviderCooldownPort>,
    upstream_info: Arc<dyn gateway_core::account::UpstreamInfoSource>,
    cookie_policy: CodexCookiePolicy,
    recovery_feedback: Mutex<RecoveryFeedback>,
    account_feedback: Arc<AccountFeedbackStats>,
    scheduling_projection: SchedulingProjectionCache,
    endpoint_protocols:
        Mutex<lru::LruCache<ProviderAccountId, (CredentialRevision, ApiKeyProtocol)>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AffinityEscapeReason {
    HardUnavailable,
    QuotaExhausted,
    Cooldown,
    LeaseSaturated,
    HigherPriority,
    PinnedAccount,
    SchedulingPolicy,
    SelectionInvariant,
}

impl AffinityEscapeReason {
    const fn as_str(self) -> &'static str {
        match self {
            Self::HardUnavailable => "hard_unavailable",
            Self::QuotaExhausted => "quota_exhausted",
            Self::Cooldown => "cooldown",
            Self::LeaseSaturated => "lease_saturated",
            Self::HigherPriority => "higher_priority",
            Self::PinnedAccount => "pinned_account",
            Self::SchedulingPolicy => "scheduling_policy",
            Self::SelectionInvariant => "selection_invariant",
        }
    }
}

#[derive(Debug, Default)]
enum AffinitySelection<'a> {
    #[default]
    Unbound,
    Preferred(&'a ProviderAccountId),
    Escaped(&'a ProviderAccountId, AffinityEscapeReason),
}

impl<'a> AffinitySelection<'a> {
    fn for_binding(
        account: &'a ProviderAccountId,
        candidates: &[AccountCandidate],
        now: SystemTime,
        pinned_account: Option<&ProviderAccountId>,
    ) -> Self {
        let status = candidates
            .iter()
            .find(|candidate| candidate.account.id() == account)
            .map(|candidate| {
                candidate
                    .account
                    .status_projection(now, candidate.signals.cooldown)
                    .status
            });
        match status {
            Some(AccountStatus::Normal) if pinned_account.is_some_and(|id| id != account) => {
                Self::Escaped(account, AffinityEscapeReason::PinnedAccount)
            }
            Some(AccountStatus::Normal) => Self::Preferred(account),
            Some(AccountStatus::QuotaExhausted) => {
                Self::Escaped(account, AffinityEscapeReason::QuotaExhausted)
            }
            Some(AccountStatus::RateLimited | AccountStatus::QuotaPaused) => {
                Self::Escaped(account, AffinityEscapeReason::Cooldown)
            }
            Some(AccountStatus::Disabled | AccountStatus::Error) | None => {
                Self::Escaped(account, AffinityEscapeReason::HardUnavailable)
            }
        }
    }

    fn bound_account(&self) -> Option<&'a ProviderAccountId> {
        match self {
            Self::Preferred(account) | Self::Escaped(account, _) => Some(account),
            Self::Unbound => None,
        }
    }

    fn preferred_account(&self) -> Option<&'a ProviderAccountId> {
        match self {
            Self::Preferred(account) => Some(account),
            _ => None,
        }
    }

    // 插件显式选号保留原裁决，委托内置调度时才应用跟随或优先规则
    fn apply_preference<'c>(
        &self,
        selection: Option<AccountSelection<'c>>,
        candidates: &'c [AccountCandidate],
        context: &AccountSelectionContext,
        excluded: &BTreeSet<ProviderAccountId>,
        follow_account: Option<&ProviderAccountId>,
    ) -> Result<Option<AccountSelection<'c>>, CredentialSelectionError> {
        if selection.is_some_and(AccountSelection::is_policy_choice) {
            return Ok(selection);
        }
        let target = if let Some(account) = follow_account {
            if context.excluded_accounts.contains(account) && !excluded.contains(account) {
                return Err(CredentialSelectionError::PolicyFiltered);
            }
            account
        } else if context.policy.account_affinity() == AccountAffinity::Preferred
            && let Some(account) = self.preferred_account()
        {
            account
        } else {
            return Ok(selection);
        };
        let mut follow_context = context.clone();
        follow_context.now = SystemTime::now();
        follow_context.excluded_accounts.extend(
            candidates
                .iter()
                .filter(|candidate| candidate.account.id() != target)
                .map(|candidate| candidate.account.id().clone()),
        );
        let preferred_selection = AccountSelector.select(candidates, &follow_context);
        Ok(if follow_account.is_some() {
            preferred_selection
        } else {
            preferred_selection.or(selection)
        })
    }

    fn escape(&mut self, reason: AffinityEscapeReason) {
        if let Self::Preferred(account) = self {
            *self = Self::Escaped(account, reason);
        }
    }

    fn observe_preferred_selection(&mut self, selection: PreferredAccountSelection) {
        match selection {
            PreferredAccountSelection::Hit => {}
            PreferredAccountSelection::OverriddenByPolicy => {
                self.escape(AffinityEscapeReason::SchedulingPolicy);
            }
            PreferredAccountSelection::Blocked(AccountSchedulingBlocker::ConcurrencyLimit) => {
                self.escape(AffinityEscapeReason::LeaseSaturated);
            }
            PreferredAccountSelection::Blocked(AccountSchedulingBlocker::LowerWeight) => {
                self.escape(AffinityEscapeReason::HigherPriority);
            }
            PreferredAccountSelection::Blocked(
                AccountSchedulingBlocker::LocalAvailability
                | AccountSchedulingBlocker::Excluded
                | AccountSchedulingBlocker::OutsideClientScope,
            )
            | PreferredAccountSelection::Missing => {
                self.escape(AffinityEscapeReason::HardUnavailable);
            }
            PreferredAccountSelection::NotRequested => {
                self.escape(AffinityEscapeReason::SelectionInvariant);
            }
        }
    }

    fn observe_lease_busy(&mut self, account_id: &ProviderAccountId) {
        if self.preferred_account() == Some(account_id) {
            self.escape(AffinityEscapeReason::LeaseSaturated);
        }
    }

    fn telemetry(
        &self,
        selected_account: &ProviderAccountId,
        cache_preference: bool,
    ) -> AffinityTelemetry {
        AffinityTelemetry {
            affinity_hit: self.preferred_account() == Some(selected_account),
            escape_reason: match self {
                Self::Escaped(_, reason) => Some(*reason),
                _ => None,
            },
            // 仅因缓存偏好而分流时，客户端的轮次状态仍没有已知归属
            account_switch: !cache_preference
                && self
                    .bound_account()
                    .is_some_and(|bound| bound != selected_account),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct AffinityTelemetry {
    affinity_hit: bool,
    escape_reason: Option<AffinityEscapeReason>,
    account_switch: bool,
}

/// 一次尝试的固定归属跨排队周期不变，会话绑定和候选资格每轮重新判断
struct AccountConstraints<'a> {
    attempt: &'a AttemptContext,
    continuation_account: Option<&'a ProviderAccountId>,
}

impl<'a> AccountConstraints<'a> {
    fn resolve(
        attempt: &'a AttemptContext,
        provider: &ProviderKind,
    ) -> Result<Self, CredentialSelectionError> {
        let continuation_account = match attempt.continuation_attempt() {
            ContinuationAttempt::Native => attempt
                .continuation()
                .and_then(gateway_core::engine::continuation::ContinuationBinding::pinned)
                .map(|continuation| continuation.account()),
            ContinuationAttempt::ReplayOwner => attempt
                .account_state_owner()
                .filter(|owner| owner.provider() == provider)
                .map(|owner| owner.account()),
            ContinuationAttempt::None
            | ContinuationAttempt::ReplayAny
            | ContinuationAttempt::RotateForClientReplay(_) => None,
        };
        if attempt
            .required_account()
            .zip(continuation_account)
            .is_some_and(|(required, owner)| required != owner)
        {
            return Err(CredentialSelectionError::NoEligibleCredential);
        }
        Ok(Self {
            attempt,
            continuation_account,
        })
    }

    fn pinned_account(&self) -> Option<&'a ProviderAccountId> {
        self.attempt
            .required_account()
            .or(self.continuation_account)
    }

    fn validate_binding(
        &self,
        binding: Option<&ProviderSessionBinding>,
    ) -> Result<(), CredentialSelectionError> {
        // 非严格模式的续写可以归属分流账号，严格绑定迁移后旧归属只能完整重放
        if self.attempt.account_selection_policy().account_affinity() == AccountAffinity::Strict
            && binding
                .zip(self.continuation_account)
                .is_some_and(|(binding, owner)| binding.account_id() != owner)
        {
            return Err(CredentialSelectionError::ContinuationOwnerChanged);
        }
        Ok(())
    }

    fn excluded_accounts(
        &self,
        candidates: &[AccountCandidate],
        follow_account: Option<&ProviderAccountId>,
        session_exclusions: Option<&ProviderSessionExclusions>,
    ) -> Result<BTreeSet<ProviderAccountId>, CredentialSelectionError> {
        let mut excluded = self.attempt.excluded_accounts().clone();
        if !self
            .attempt
            .account_eligibility()
            .bypasses_local_eligibility()
        {
            for candidate in candidates {
                if self
                    .attempt
                    .excludes_proxy(candidate.account.outbound_proxy())
                {
                    excluded.insert(candidate.account.id().clone());
                }
                if candidate.account.quota_paused() {
                    if follow_account == Some(candidate.account.id()) {
                        return Err(CredentialSelectionError::PolicyFiltered);
                    }
                    excluded.insert(candidate.account.id().clone());
                }
            }
        }
        if let Some(state) = session_exclusions {
            excluded.extend(state.excluded_accounts().iter().cloned());
        }
        // 原生续写归属和显式固定账号优先于会话偏好，不能把增量状态发送给其他账号
        if let Some(required) = self.pinned_account() {
            excluded.extend(
                candidates
                    .iter()
                    .filter(|candidate| candidate.account.id() != required)
                    .map(|candidate| candidate.account.id().clone()),
            );
        }
        Ok(excluded)
    }
}

impl CodexCredentialSelector {
    #[must_use]
    // 选择器显式持有各能力边界，避免把 Provider 私有服务重新包装成通用容器
    #[expect(clippy::too_many_arguments)]
    pub fn new(
        provider_kind: ProviderKind,
        repository: CodexCredentialRepository,
        leases: Arc<dyn ProviderLeasePort>,
        session_affinity: Arc<dyn ProviderSessionAffinityPort>,
        session_exclusions: Arc<dyn ProviderSessionExclusionPort>,
        quota: Arc<CodexCredentialQuotaService>,
        catalog: Arc<CodexCredentialCatalogService>,
        cooldowns: Arc<dyn ProviderCooldownPort>,
        account_feedback: Arc<AccountFeedbackStats>,
        cookie_policy: CodexCookiePolicy,
        upstream_info: Arc<dyn gateway_core::account::UpstreamInfoSource>,
    ) -> Self {
        Self {
            provider_kind,
            repository,
            leases,
            session_affinity,
            session_exclusions,
            quota,
            catalog,
            cooldowns,
            upstream_info,
            cookie_policy,
            recovery_feedback: Mutex::default(),
            waiting: ConcurrencyWaitQueue::default(),
            reserved_waiting: ConcurrencyWaitQueue::default(),
            account_feedback,
            scheduling_projection: SchedulingProjectionCache::default(),
            endpoint_protocols: Mutex::new(lru::LruCache::new(
                std::num::NonZeroUsize::new(8192).expect("positive capacity"),
            )),
        }
    }

    pub async fn select(
        &self,
        request: &SelectCodexCredential<'_>,
    ) -> Result<CodexCredentialLease, CredentialSelectionError> {
        let input = CredentialSelectionInput {
            daybreak: None,
            managed_upstream: false,
            native_protocol: NativeProtocol::for_source(request.protocol),
            websocket_requirement: WebSocketRequirement::Optional,
            request_url: request.request_url,
            attempt: request.attempt,
            session_affinity_key: request.session_affinity_key,
            session_affinity_observation: None,
            guardian: false,
        };
        self.select_inner(
            &input,
            None,
            CodexSelectionModel::Requested(request.upstream_model),
        )
        .await
    }

    pub(crate) fn is_peer(&self, account: &ProviderAccount) -> bool {
        self.upstream_info.is_peer(account)
    }

    fn scheduling_signals(
        &self,
        account: &ProviderAccount,
        model: CodexSelectionModel<'_>,
        strategy: RotationStrategy,
    ) -> (
        Option<AccountQuotaSignals>,
        Option<gateway_core::account::AccountConcurrencyLimit>,
    ) {
        if account.authentication_kind() == CODEX_AUTHENTICATION_KIND_OAUTH {
            return (self.quota.scheduling_signals(account), None);
        }
        let Some(signal) = self
            .upstream_info
            .signal(account, model.model(), SystemTime::now())
        else {
            return (None, None);
        };
        let quota = (strategy == RotationStrategy::Smart).then(|| {
            let rank = if signal.exhausted {
                Some(0)
            } else {
                signal
                    .remaining_percent
                    .map(|percent| (percent.clamp(0.0, 100.0) * 100.0).round() as u64)
            };
            AccountQuotaSignals::new(None, rank)
        });
        (quota, signal.concurrency_limit)
    }

    pub(crate) async fn select_generation(
        &self,
        request: &SelectCodexCredential<'_>,
        constraints: GenerationConstraints<'_>,
    ) -> Result<CodexCredentialLease, CredentialSelectionError> {
        let input = CredentialSelectionInput {
            daybreak: constraints.daybreak,
            managed_upstream: true,
            native_protocol: NativeProtocol::for_source(request.protocol),
            websocket_requirement: constraints.websocket_requirement,
            request_url: request.request_url,
            attempt: request.attempt,
            session_affinity_key: request.session_affinity_key,
            session_affinity_observation: constraints.session_affinity,
            guardian: constraints.guardian,
        };
        self.select_inner(
            &input,
            constraints.cyber_policy_session_key,
            CodexSelectionModel::Requested(request.upstream_model),
        )
        .await
    }

    /// 中间件完成请求改写后，用真实 OpenAI 会话事实复验已持有的租约
    ///
    /// 此处只复用既有亲和与 cyber-policy 端口，不再次选号；冲突必须在发送前失败，
    /// 避免同一 attempt 持有旧租约时重入账号选择
    pub(crate) async fn validate_selected_affinity(
        &self,
        lease: &mut CodexCredentialLease,
        session_affinity: Option<&CodexSessionAffinity>,
        cyber_policy_session_key: Option<&ProviderSessionAffinityKey>,
        policy: AccountSelectionPolicy,
    ) -> Result<(), CredentialSelectionError> {
        let selected_account = lease.account.id().clone();
        if let Some(affinity) = session_affinity
            && lease.admitted_session.as_ref() != Some(affinity.key())
        {
            let current = self.lookup_session_affinity(affinity.key()).await?;
            if current
                .as_ref()
                .is_some_and(|binding| binding.account_id() != &selected_account)
                || !self
                    .admit_account(ProviderAccountAdmission::Session(ProviderSessionClaim {
                        key: affinity.key(),
                        expected: current.as_ref(),
                        account: &selected_account,
                        ttl: policy.session_affinity_ttl(),
                    }))
                    .await?
            {
                return Err(CredentialSelectionError::SessionBound(Box::new(
                    CredentialSelectionError::NoEligibleCredential,
                )));
            }
            lease.admitted_session = Some(affinity.key().clone());
        }

        let cyber_policy_scope = self
            .prepare_cyber_policy_scope(cyber_policy_session_key)
            .await;
        if cyber_policy_scope
            .as_ref()
            .and_then(|scope| scope.state.as_ref())
            .is_some_and(|state| state.excluded_accounts().contains(&selected_account))
        {
            return Err(CredentialSelectionError::SessionPolicyRestricted);
        }
        lease.cyber_policy_scope = cyber_policy_scope;
        Ok(())
    }

    /// 为不属于 Responses 文本模型目录的 Provider 原生端点选择账号
    ///
    /// 账号范围、健康度、配额、并发租约、cookie 与认证准备仍走同一套选择链路；
    /// Images 与 live 语音按实际请求模型执行账号权限，不依赖文本模型目录
    pub(crate) async fn select_for_provider_endpoint(
        &self,
        request: &SelectCodexProviderEndpointCredential<'_>,
    ) -> Result<CodexCredentialLease, CredentialSelectionError> {
        let input = CredentialSelectionInput {
            daybreak: None,
            native_protocol: NativeProtocol::Fixed(ApiKeyProtocol::Responses),
            managed_upstream: false,
            websocket_requirement: WebSocketRequirement::Optional,
            request_url: request.request_url,
            attempt: request.attempt,
            session_affinity_key: request.session_affinity.map(CodexSessionAffinity::key),
            session_affinity_observation: request.session_affinity,
            guardian: false,
        };
        self.select_inner(&input, None, request.model).await
    }

    async fn select_inner(
        &self,
        request: &CredentialSelectionInput<'_>,
        cyber_policy_session_key: Option<&ProviderSessionAffinityKey>,
        model: CodexSelectionModel<'_>,
    ) -> Result<CodexCredentialLease, CredentialSelectionError> {
        let policy = request.attempt.account_selection_policy();
        let follow_only = !request.attempt.is_diagnostic_required_account()
            && policy.account_affinity() == AccountAffinity::Strict
            && request
                .session_affinity_observation
                .is_some_and(CodexSessionAffinity::follow_only);
        let select = |queue_policy, queue_rejection| {
            self.select_inner_loop(
                request,
                cyber_policy_session_key,
                model,
                follow_only,
                queue_policy,
                queue_rejection,
            )
        };
        let selection = async {
            if request.attempt.continuation_attempt()
                == ContinuationAttempt::RotateForClientReplay(
                    ClientReplayTrigger::AccountQueueTimeout,
                )
            {
                let queue = ConcurrencyQueuePolicy {
                    max_waiting: 0,
                    ..policy.queue_policy()
                };
                return select(queue, Some(QueueRejection::Timeout)).await;
            }
            let rejection = match select(policy.queue_policy(), None).await {
                Err(CredentialSelectionError::QueueRejected(reason))
                    if !follow_only
                        && request.attempt.required_account().is_none()
                        && matches!(
                            request.attempt.continuation_attempt(),
                            ContinuationAttempt::None
                                | ContinuationAttempt::ReplayAny
                                | ContinuationAttempt::RotateForClientReplay(_)
                        ) =>
                {
                    reason
                }
                result => return result,
            };
            policy
                .reselect_after_queue_rejection(
                    rejection,
                    request.attempt.deadline().remaining(),
                    |queue| {
                        request.attempt.trace().record(
                            "account.queue.reselect",
                            serde_json::json!({"reason": rejection.to_string()}),
                        );
                        select(queue, Some(rejection))
                    },
                    |err| {
                        matches!(
                            err,
                            CredentialSelectionError::CapacityUnavailable { .. }
                                | CredentialSelectionError::NoEligibleCredential
                                | CredentialSelectionError::WebSocketUnavailable { .. }
                                | CredentialSelectionError::QuotaExhausted
                        )
                    },
                )
                .await
        };
        let result = tokio::select! {
            biased;
            () = request.attempt.cancellation().cancelled() => Err(CredentialSelectionError::Cancelled),
            result = selection => result,
        };
        result.map_err(|error| {
            if follow_only
                && !matches!(
                    error,
                    CredentialSelectionError::SessionBound(_)
                        | CredentialSelectionError::ContinuationOwnerChanged
                        | CredentialSelectionError::PolicyFiltered
                        | CredentialSelectionError::PolicyRejected
                        | CredentialSelectionError::PolicyUnavailable
                )
            {
                CredentialSelectionError::SessionBound(Box::new(error))
            } else {
                error
            }
        })
    }

    async fn load_candidate_accounts(
        &self,
        attempt: &AttemptContext,
        model: CodexSelectionModel<'_>,
        adapter_model: Option<&UpstreamModelId>,
        only_account: Option<&ProviderAccountId>,
    ) -> Result<Vec<ProviderAccount>, CredentialSelectionError> {
        let diagnostic = attempt.account_eligibility().bypasses_local_eligibility();
        // 固定归属或已有完整投影时只重查目标账号，诊断允许读取停用账号
        if let Some(id) = only_account {
            let account = self
                .repository
                .store()
                .get_account(id)
                .await
                .map_err(|source| CredentialSelectionError::Store(ErrorSource::new(source)))?;
            return Ok(account
                .filter(|account| diagnostic || account.enabled())
                .into_iter()
                .collect());
        }
        if diagnostic {
            return Ok(self.repository.list_for_provider(false).await?);
        }
        let account_ids: Vec<_> = attempt
            .account_scope()
            .into_iter()
            .flat_map(|scope| scope.allowed_account_ids().cloned())
            .collect();
        let omissions = match (model, attempt.account_scope()) {
            (CodexSelectionModel::Requested(model), Some(scope)) => {
                self.catalog.omissions(model, &account_ids, |id| {
                    scope.directory().account(id).is_some_and(|account| {
                        account.model_access().mode() == AccountModelAccessMode::Allowlist
                    }) || adapter_model.is_some_and(|model| {
                        !matches!(
                            attempt.upstream_adapter_for_account(&self.provider_kind, model, id),
                            Ok(None)
                        )
                    })
                })
            }
            _ => None,
        };
        let Some(filter) = omissions else {
            return Ok(self.repository.list_for_accounts(&account_ids).await?);
        };
        let candidates = self
            .repository
            .store()
            .list_catalog_candidates(&self.provider_kind, &account_ids, &filter)
            .await
            .map_err(CredentialRepositoryError::from)?;
        if attempt.trace().is_enabled() {
            attempt.trace().record(
                "account.catalog_candidates",
                serde_json::json!({
                    "scopedCount": account_ids.len(),
                    "candidateCount": candidates.len(),
                }),
            );
        }
        Ok(candidates)
    }

    async fn load_candidate_cooldowns(
        &self,
        accounts: &[ProviderAccount],
        account_ids: &[ProviderAccountId],
        native_accounts: &BTreeSet<ProviderAccountId>,
        model: CodexSelectionModel<'_>,
    ) -> (
        HashMap<ProviderAccountId, AccountCooldown>,
        BTreeSet<ProviderAccountId>,
    ) {
        let native = accounts
            .iter()
            .filter(|account| native_accounts.contains(account.id()));
        let model_cooldowns = async {
            let CodexSelectionModel::Requested(model) = model else {
                return Vec::new();
            };
            let Ok(model) = UpstreamModelId::new(model) else {
                return Vec::new();
            };
            let ids: Vec<_> = native.clone().map(|account| account.id().clone()).collect();
            self.cooldowns
                .read_scoped_many(&ids, &ProviderCooldownScope::upstream_model(model))
                .await
        };
        let (account_cooldowns, model_cooldowns) =
            futures::join!(self.cooldowns.read_many(account_ids), model_cooldowns);
        let mut active: HashMap<_, _> = account_ids
            .iter()
            .zip(account_cooldowns)
            .filter_map(|(id, cooldown)| {
                let state = cooldown.ok().flatten()?.scheduling_state();
                state
                    .is_active(SystemTime::now())
                    .then(|| (id.clone(), state))
            })
            .collect();
        let mut model_rate_limited_accounts = BTreeSet::new();
        for (account, cooldown) in native.zip(model_cooldowns) {
            if let Some(cooldown) = cooldown.ok().flatten().filter(|cooldown| {
                cooldown.credential_revision() == account.revision()
                    && (cooldown.quota_probe().is_some() || cooldown.until() > SystemTime::now())
            }) {
                if let Some(probe) = cooldown.quota_probe() {
                    active.insert(
                        account.id().clone(),
                        AccountCooldown {
                            kind: AccountCooldownKind::ModelQuotaProbe,
                            until: probe.at,
                        },
                    );
                    continue;
                }
                if cooldown.rate_limited_until() == Some(cooldown.until()) {
                    model_rate_limited_accounts.insert(account.id().clone());
                }
                // 两种冷却取较晚期限，保留账号级冷却的恢复探测语义
                active
                    .entry(account.id().clone())
                    .and_modify(|state| state.until = state.until.max(cooldown.until()))
                    .or_insert(AccountCooldown {
                        until: cooldown.until(),
                        kind: AccountCooldownKind::RateLimit,
                    });
            }
        }
        (active, model_rate_limited_accounts)
    }

    // 资格变化时先回到完整候选评估，避免占用即将放弃的租约
    async fn reload_for_lease(
        &self,
        attempt: &AttemptContext,
        selected: &AccountCandidate,
        context: &mut AccountSelectionContext,
        projection_key: Option<&SchedulingProjectionKey>,
        snapshot_retries: &mut u32,
    ) -> Result<Option<(ProviderAccount, CodexRuntimeCredential)>, CredentialSelectionError> {
        let (account, runtime) = match self
            .repository
            .reload_selected_credential(&selected.account)
            .await
        {
            Ok(reloaded) => reloaded,
            Err(CredentialRepositoryError::RevisionConflict(_)) => {
                if let Some(key) = projection_key {
                    self.scheduling_projection.invalidate(key);
                }
                retry_account_snapshot(attempt, &selected.account, snapshot_retries)?;
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
        // 快照一致仍可能在插件选号或异步重读时跨过凭据到期或排班边界
        context.now = SystemTime::now();
        if !context.eligibility.bypasses_local_eligibility()
            && (account
                .status_projection(context.now, selected.signals.cooldown)
                .status
                != AccountStatus::Normal
                || !context.allows_shift(selected))
        {
            return Ok(None);
        }
        Ok(Some((account, runtime)))
    }

    async fn select_inner_loop(
        &self,
        request: &CredentialSelectionInput<'_>,
        cyber_policy_session_key: Option<&ProviderSessionAffinityKey>,
        model: CodexSelectionModel<'_>,
        follow_only: bool,
        mut queue_policy: ConcurrencyQueuePolicy,
        queue_rejection: Option<QueueRejection>,
    ) -> Result<CodexCredentialLease, CredentialSelectionError> {
        let adapter_model = match model {
            CodexSelectionModel::Requested(model) if request.managed_upstream => Some(
                UpstreamModelId::new(model)
                    .map_err(|_| CredentialSelectionError::NoEligibleCredential)?,
            ),
            _ => None,
        };
        let eligibility = request.attempt.account_eligibility();
        let diagnostic = eligibility.bypasses_local_eligibility();
        let mut binding_key = request.session_affinity_key.filter(|_| !diagnostic);
        let cache_preference = request
            .session_affinity_observation
            .is_some_and(CodexSessionAffinity::is_cache_preference);
        let affinity_mode = request
            .attempt
            .account_selection_policy()
            .account_affinity();
        if follow_only {
            // 关闭普通账号排队不能放开后代线程换号，沿用队列时间设置并保留有界人数
            queue_policy.max_waiting = if queue_policy.max_waiting == 0 {
                1_000
            } else {
                queue_policy.max_waiting
            };
            if queue_policy.timeout.is_zero() {
                queue_policy.timeout = Duration::from_secs(30);
            }
        }
        // 审批使用独立容量与等待队列，任一池饱和都不能阻塞另一池取得空闲名额
        let reserve = request
            .attempt
            .account_selection_policy()
            .openai_guardian_reserved_concurrency();
        let prioritized = request.guardian && reserve > 0;
        let reserved_concurrency = if prioritized { reserve } else { 0 };
        let concurrency_pool = if prioritized {
            ProviderConcurrencyPool::Reserved
        } else {
            ProviderConcurrencyPool::Shared
        };
        let constraints = AccountConstraints::resolve(request.attempt, &self.provider_kind)?;
        let pinned_account = constraints.pinned_account();
        let mut waiting = CapacityWait::new(
            if prioritized {
                &self.reserved_waiting
            } else {
                &self.waiting
            },
            queue_policy,
            request.attempt.deadline().at(),
            request.attempt.concurrency_wait_budget(),
        )
        .with_periodic_recheck(binding_key.is_some() || pinned_account.is_none())
        .with_priority(if prioritized {
            WaitPriority::High
        } else {
            WaitPriority::Normal
        });
        let projection_key = match (model, request.attempt.account_scope()) {
            (CodexSelectionModel::Requested(model), Some(scope))
                if !diagnostic
                    && pinned_account.is_none()
                    && binding_key.is_some()
                    && affinity_mode != AccountAffinity::Relaxed
                    && request.attempt.request_policy_context().is_none()
                    && adapter_model.as_ref().is_none_or(|model| {
                        matches!(
                            request.attempt.upstream_adapter(&self.provider_kind, model),
                            Ok(gateway_core::engine::upstream_adapter::UpstreamAdapterSelection::Native)
                        )
                    }) => Some(SchedulingProjectionKey {
                        client_key: request.attempt.client_api_key_ref().clone(),
                        scope: Arc::clone(scope),
                        model: model.to_owned(),
                        daybreak: request.daybreak,
                        native_protocol: request.native_protocol,
                        policy: request.attempt.account_selection_policy(),
                        websocket_requirement: request.websocket_requirement,
                        concurrency_pool,
                    }),
            _ => None,
        };
        let mut refresh_candidates = false;
        let mut queued_binding = None;
        let mut snapshot_retries = 0;
        'capacity: loop {
            let binding = if let Some(key) = binding_key {
                match self.lookup_session_affinity(key).await {
                    Ok(binding) => binding,
                    Err(error)
                        if cache_preference && affinity_mode == AccountAffinity::Preferred =>
                    {
                        // 只有优先模式允许丢失缓存偏好；严格模式不能绕过绑定发送
                        tracing::warn!(%error, "OpenAI cache preference lookup unavailable");
                        binding_key = None;
                        None
                    }
                    Err(error) => return Err(error),
                }
            } else {
                None
            };
            constraints.validate_binding(binding.as_ref())?;
            let force_full = std::mem::take(&mut refresh_candidates);
            // 只有固定归属的等待者可缩小重查范围，可分流请求还需发现其他账号释放的容量
            let queued_account = waiting
                .queued_key()
                .filter(|&queued| {
                    !force_full
                        && queued_binding == binding
                        && request.attempt.request_policy_context().is_none()
                        && (pinned_account == Some(queued)
                            || (follow_only || affinity_mode == AccountAffinity::Strict)
                                && binding
                                    .as_ref()
                                    .is_some_and(|binding| binding.account_id() == queued))
                })
                .cloned();
            queued_binding = binding.clone();
            let (projection, projection_fill) = match (projection_key.as_ref(), binding.as_ref()) {
                (Some(key), Some(_)) if !force_full && queued_account.is_none() => {
                    self.scheduling_projection.read(key).await
                }
                _ => (None, None),
            };
            let projection = projection.filter(|candidates| {
                binding.as_ref().is_some_and(|binding| {
                    candidates
                        .iter()
                        .any(|candidate| candidate.account.id() == binding.account_id())
                })
            });
            let projected_account = projection
                .as_ref()
                .and_then(|_| binding.as_ref().map(ProviderSessionBinding::account_id));
            let projection_started = std::time::Instant::now();
            let only_account = pinned_account
                .or(queued_account.as_ref())
                .or(projected_account);
            let accounts = self
                .load_candidate_accounts(
                    request.attempt,
                    model,
                    adapter_model.as_ref(),
                    only_account,
                )
                .await?;
            let image_primary = binding
                .as_ref()
                .filter(|_| {
                    matches!(model, CodexSelectionModel::Image(_))
                        && affinity_mode == AccountAffinity::Strict
                        && pinned_account.is_none()
                })
                .map(ProviderSessionBinding::account_id)
                .filter(|id| accounts.iter().any(|account| account.id() == *id));
            let mut model_access_rejected = 0_usize;
            let accounts = accounts
                .into_iter()
                .filter(|account| {
                    account.provider() == &self.provider_kind
                        && (diagnostic
                            || request
                                .attempt
                                .account_scope()
                                .is_some_and(|scope| scope.allows(account.id())))
                        && model.allows_account(account)
                        && (diagnostic || {
                            let allowed = request
                                .attempt
                                .account_scope()
                                .is_some_and(|scope| model.allows(scope, account.id()));
                            if !allowed {
                                model_access_rejected += 1;
                            }
                            allowed
                        })
                })
                .collect::<Vec<_>>();
            let mut eligible = Vec::with_capacity(accounts.len());
            let catalog_snapshot = self
                .catalog
                .snapshot_after_cookies(&accounts)
                .await
                .ok()
                .flatten();
            let catalog = match (model, request.attempt.account_scope()) {
                (CodexSelectionModel::Requested(model), Some(scope)) if !diagnostic => {
                    catalog_snapshot
                        .as_ref()
                        .map(|snapshot| (snapshot, model, scope, SystemTime::now()))
                }
                _ => None,
            };
            let mut catalog_rejected = 0_usize;
            let mut websocket_rejected = false;
            let mut native_accounts = BTreeSet::new();
            for account in accounts {
                let adapter = if let Some(model) = adapter_model.as_ref() {
                    match request.attempt.upstream_adapter_for_account(
                        &self.provider_kind,
                        model,
                        account.id(),
                    ) {
                        Ok(adapter) => adapter,
                        // 已匹配但不可用的适配器不能回退到该账号的原生目标
                        Err(_) => continue,
                    }
                } else {
                    None
                };
                if account.authentication_kind() == super::SIWC
                    && (adapter.is_some() || request.guardian)
                {
                    continue;
                }
                if adapter.as_ref().is_some_and(|adapter| {
                    !adapter.supports_authentication(account.authentication_kind())
                }) {
                    continue;
                }
                // 白名单只能放行目录外模型，不能授予 Daybreak 或借用其他账号的档位
                if let Some(tier) = request.daybreak
                    && (adapter.is_some()
                        || !catalog_snapshot.as_ref().zip(model.model()).is_some_and(
                            |(snapshot, id)| snapshot.supports_daybreak(&account, id, tier),
                        ))
                {
                    catalog_rejected += 1;
                    continue;
                }
                // 受管适配器拥有其上游模型合同，不套用原生目录与拒绝反馈
                if adapter.is_none() {
                    if request.daybreak.is_none()
                        && catalog
                            .as_ref()
                            .is_some_and(|(snapshot, model, scope, now)| {
                                snapshot.excludes(&account, model, *now)
                                    && scope.directory().account(account.id()).is_none_or(|a| {
                                        a.model_access().mode() != AccountModelAccessMode::Allowlist
                                    })
                            })
                    {
                        catalog_rejected += 1;
                        continue;
                    }
                    native_accounts.insert(account.id().clone());
                }
                if adapter.is_none()
                    && matches!(request.native_protocol, NativeProtocol::Unsupported)
                {
                    continue;
                }
                let required_protocol = match request.native_protocol {
                    NativeProtocol::Fixed(protocol) => Some(protocol),
                    NativeProtocol::Chat | NativeProtocol::Unsupported => None,
                };
                // OAuth 的原生协议固定，只有 API Key 需要读取与 revision 绑定的协议配置
                if adapter.is_none()
                    && account.authentication_kind() != super::CODEX_AUTHENTICATION_KIND_API_KEY
                    && required_protocol == Some(ApiKeyProtocol::Messages)
                {
                    continue;
                }
                let check_protocol = required_protocol.is_some()
                    && account.authentication_kind() == super::CODEX_AUTHENTICATION_KIND_API_KEY;
                let check_ws = pinned_account.is_none_or(|id| id == account.id())
                    && match request.websocket_requirement {
                        WebSocketRequirement::Optional => false,
                        WebSocketRequirement::WithoutStorage => {
                            account.authentication_kind() == super::SIWC
                        }
                        WebSocketRequirement::Required => true,
                    };
                if adapter.is_none() && (check_protocol || check_ws) {
                    // 只复用同 revision 的协议类型；选中后仍以完整账号快照重读凭据
                    if check_protocol && !check_ws {
                        let cached = self
                            .endpoint_protocols
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .get(account.id())
                            .copied()
                            .filter(|(rev, _)| *rev == account.revision());
                        if let Some((_, protocol)) = cached {
                            if Some(protocol) == required_protocol {
                                eligible.push(account);
                            }
                            continue;
                        }
                    }
                    let runtime = match self.repository.reload_selected_credential(&account).await {
                        Ok((_, runtime)) => runtime,
                        Err(CredentialRepositoryError::RevisionConflict(_)) => {
                            if let Some(key) = projection_key.as_ref() {
                                self.scheduling_projection.invalidate(key);
                            }
                            refresh_candidates = true;
                            retry_account_snapshot(
                                request.attempt,
                                &account,
                                &mut snapshot_retries,
                            )?;
                            continue 'capacity;
                        }
                        // 非固定账号的损坏凭据不能阻断其余账号的传输资格检查
                        Err(CredentialRepositoryError::InvalidCredentialData(_))
                            if pinned_account.is_none() =>
                        {
                            continue;
                        }
                        Err(error) => return Err(error.into()),
                    };
                    if check_protocol {
                        self.endpoint_protocols
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .put(
                                account.id().clone(),
                                (account.revision(), runtime.authentication.api_protocol()),
                            );
                    }
                    if required_protocol
                        .is_some_and(|protocol| runtime.authentication.api_protocol() != protocol)
                    {
                        continue;
                    }
                    if check_ws && runtime.transport == super::ResponsesTransport::Http {
                        // 仅记录基础状态正常的 HTTP 账号，失效或已耗尽账号不能掩盖真实额度失败
                        websocket_rejected |= (diagnostic
                            || account.status_projection(SystemTime::now(), None).status
                                == AccountStatus::Normal)
                            && !request.attempt.excluded_accounts().contains(account.id())
                            && !request.attempt.excludes_proxy(account.outbound_proxy());
                        continue;
                    }
                }
                eligible.push(account);
            }
            let accounts = eligible;
            if catalog_rejected > 0 && request.attempt.trace().is_enabled() {
                request.attempt.trace().record(
                    "account.model_catalog",
                    serde_json::json!({"rejectedCount": catalog_rejected}),
                );
            }
            if model_access_rejected > 0 && request.attempt.trace().is_enabled() {
                request.attempt.trace().record(
                    "account.model_access",
                    serde_json::json!({"rejectedCount": model_access_rejected}),
                );
            }
            if !diagnostic {
                self.quota.prepare_scheduling(&accounts).await;
            }
            let account_ids = accounts
                .iter()
                .map(|account| account.id().clone())
                .collect::<Vec<_>>();
            // 主账号在授权池内，但未通过 Images 的模型、套餐或协议筛选时，只为本次图片借号
            let image_primary_to_keep = image_primary.filter(|id| !account_ids.contains(id));
            if image_primary_to_keep.is_some() && queued_account.is_some() {
                // 排队期间主账号的资格可能变化，先恢复完整候选再找可用的生图账号
                refresh_candidates = true;
                continue 'capacity;
            }
            let follow_only = follow_only && image_primary_to_keep.is_none();
            let (rate_limits, model_rate_limited_accounts) = if diagnostic {
                Default::default()
            } else {
                self.load_candidate_cooldowns(&accounts, &account_ids, &native_accounts, model)
                    .await
            };
            let policy = request.attempt.account_selection_policy();
            let client_key = request.attempt.client_api_key_ref();
            let use_assignment_cursor = policy.strategy() == RotationStrategy::RoundRobin
                && pinned_account.is_none()
                && !(binding.is_some()
                    && (follow_only || affinity_mode == AccountAffinity::Preferred))
                && queued_account.is_none();
            let (scheduling, assignment_cursor, planned_resets) = futures::try_join!(
                self.leases.load_state(
                    client_key,
                    &self.provider_kind,
                    &account_ids,
                    concurrency_pool
                ),
                async {
                    if use_assignment_cursor {
                        self.session_affinity
                            .round_robin_cursor(&self.provider_kind, client_key)
                            .await
                            .map(Some)
                    } else {
                        Ok(None)
                    }
                },
                async {
                    if policy.strategy() != RotationStrategy::QuotaResetPriority
                        || !policy.quota_reset_window_weights().includes_weekly()
                        || projection.is_some()
                        || accounts.len() < 2
                    {
                        return Ok(Default::default());
                    }
                    let oauth_ids = accounts
                        .iter()
                        .filter(|account| {
                            account.authentication_kind() == CODEX_AUTHENTICATION_KIND_OAUTH
                        })
                        .map(|account| account.id().clone())
                        .collect::<Vec<_>>();
                    if oauth_ids.is_empty() {
                        return Ok(Default::default());
                    }
                    let deadlines = tokio::time::timeout(
                        PLANNED_RESET_LOOKUP_TIMEOUT,
                        self.repository.store().planned_weekly_resets(&oauth_ids),
                    )
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .unwrap_or_default();
                    Ok(deadlines)
                },
            )?;
            let round_robin_cursor =
                if affinity_mode == AccountAffinity::Preferred && binding.is_some() {
                    use sha2::{Digest, Sha256};
                    binding_key.map_or_else(
                        || scheduling.round_robin_cursor(),
                        |key| {
                            let digest = Sha256::digest(key.expose_to_store().as_bytes());
                            let mut bytes = [0; 8];
                            bytes.copy_from_slice(&digest[..8]);
                            u64::from_be_bytes(bytes)
                        },
                    )
                } else {
                    assignment_cursor.unwrap_or_else(|| scheduling.round_robin_cursor())
                };
            let mut candidates = accounts
                .into_iter()
                .map(|account| {
                    let health = self
                        .account_feedback
                        .scheduling_signals(&self.provider_kind, account.id());
                    let (quota, inherited_concurrency) =
                        self.scheduling_signals(&account, model, policy.strategy());
                    let mut signals = scheduling
                        .signals()
                        .get(account.id())
                        .cloned()
                        .unwrap_or(AccountRuntimeSignals {
                            in_flight: 0,
                            recent_requests: 0,
                            last_started_at: None,
                            quota_reset_at: None,
                            weekly_used_percent: None,
                            quota_reset_windows: None,
                            quota_remaining_rank: None,
                            cooldown: None,
                            failure_rate_basis_points: None,
                            first_output_latency_ms: None,
                        })
                        .with_provider_quota(quota)
                        .with_rate_limit(rate_limits.get(account.id()).copied())
                        .with_runtime_health(health.0, health.1);
                    signals.recent_requests = self.account_feedback.recent_requests(
                        &self.provider_kind,
                        account.id(),
                        model.model(),
                    );
                    AccountCandidate {
                        account,
                        signals,
                        inherited_concurrency,
                        planned_weekly_reset: None,
                    }
                })
                .collect::<Vec<_>>();
            if let Some(projection) = projection.as_ref() {
                let Some(current) = candidates.pop() else {
                    if let Some(key) = projection_key.as_ref() {
                        self.scheduling_projection.invalidate(key);
                    }
                    refresh_candidates = true;
                    continue 'capacity;
                };
                // 完整候选投影只复用其余账号的短时观测，主账号始终使用本轮实时结果
                candidates = projection
                    .iter()
                    .map(|candidate| {
                        if candidate.account.id() == current.account.id() {
                            current.clone()
                        } else {
                            candidate.clone()
                        }
                    })
                    .collect();
            } else if queued_account.is_none()
                && let Some(key) = projection_key.as_ref()
            {
                self.scheduling_projection
                    .publish(key.clone(), projection_started, &candidates);
            }
            drop(projection_fill);
            if !planned_resets.is_empty() {
                for candidate in &mut candidates {
                    candidate.planned_weekly_reset =
                        planned_resets.get(candidate.account.id()).copied();
                }
            }
            let mut affinity = binding
                .as_ref()
                .filter(|_| affinity_mode != AccountAffinity::Relaxed)
                .map_or_else(AffinitySelection::default, |binding| {
                    AffinitySelection::for_binding(
                        binding.account_id(),
                        &candidates,
                        SystemTime::now(),
                        pinned_account,
                    )
                });
            let cyber_policy_scope = self
                .prepare_cyber_policy_scope(cyber_policy_session_key)
                .await;
            let bound_account = binding.as_ref().map(ProviderSessionBinding::account_id);
            let follow_account = bound_account.filter(|_| follow_only);
            let ownership = AccountScheduleOwnership {
                bound_account: bound_account.filter(|_| !cache_preference),
                follow_only,
                pinned_account,
            };
            let session_exclusions = cyber_policy_scope
                .as_ref()
                .and_then(|scope| scope.state.as_ref());
            let excluded =
                constraints.excluded_accounts(&candidates, follow_account, session_exclusions)?;
            let mut shortest_retry = None;
            let mut busy_accounts = BTreeSet::new();
            let binding_wait_error = |rejection| {
                if rejection == QueueRejection::Timeout
                    && pinned_account.is_none()
                    && let Some(account) = follow_account
                    && !account_ids.contains(account)
                {
                    // 仅在本次授权范围内区分明确的模型限制，其余资格缺失不推测原因
                    let reason = match (model.model(), request.attempt.account_scope()) {
                        (Some(model), Some(scope))
                            if scope.allows(account) && !scope.allows_model(account, model) =>
                        {
                            "The parent session's account does not allow the requested model."
                        }
                        _ => "The parent session's account cannot serve this request.",
                    };
                    CredentialSelectionError::IneligibleSessionAccountTimeout(reason)
                } else {
                    CredentialSelectionError::QueueRejected(rejection)
                }
            };
            loop {
                let preferred = pinned_account.or_else(|| affinity.preferred_account());
                let mut context = AccountSelectionContext {
                    policy,
                    now: SystemTime::now(),
                    excluded_accounts: excluded.clone(),
                    busy_accounts: busy_accounts.clone(),
                    preferred_account: preferred.cloned(),
                    bound_session_account: constraints
                        .continuation_account
                        .or(ownership.bound_account)
                        .cloned(),
                    preferred_account_overrides_weight: true,
                    round_robin_cursor,
                    eligibility,
                    account_scope: request.attempt.account_scope().cloned(),
                    reserved_concurrency,
                };
                context.prefer_retained_shift_owner(&candidates);
                let off_shift = |id: &ProviderAccountId| {
                    !diagnostic
                        && candidates
                            .iter()
                            .find(|c| c.account.id() == id)
                            .is_some_and(|c| !context.allows_shift(c))
                };
                if constraints.continuation_account.is_some_and(off_shift) {
                    return Err(CredentialSelectionError::ContinuationOwnerChanged);
                }
                let binding_off_shift = bound_account.is_some_and(off_shift);
                for candidate in &candidates {
                    if !waiting.can_try(candidate.account.id()) {
                        context.busy_accounts.insert(candidate.account.id().clone());
                    }
                }
                let selection = match request
                    .attempt
                    .select_account(
                        &self.provider_kind,
                        model.model(),
                        &candidates,
                        &mut context,
                        ownership,
                    )
                    .await
                {
                    Ok(selection) => selection,
                    Err(AccountPolicyError::StaleCandidate) => continue 'capacity,
                    Err(AccountPolicyError::Filtered) => {
                        return Err(CredentialSelectionError::PolicyFiltered);
                    }
                    Err(AccountPolicyError::Rejected) => {
                        return Err(CredentialSelectionError::PolicyRejected);
                    }
                    Err(AccountPolicyError::Fault) => {
                        return Err(CredentialSelectionError::PolicyUnavailable);
                    }
                };
                let mut wait_candidates = AccountSelector.wait_candidates(&candidates, &context);
                if let Some(queued) = queued_account.as_ref() {
                    if waiting.can_try(queued) && selection.is_some() {
                        // 目标已有空位，恢复完整容量观测后再尝试准入
                        refresh_candidates = true;
                    } else if follow_only || wait_candidates.contains(queued) {
                        waiting
                            .wait(std::slice::from_ref(queued))
                            .await
                            .map_err(binding_wait_error)?;
                    } else {
                        refresh_candidates = true;
                    }
                    continue 'capacity;
                }
                let preferred_wait = preferred.filter(|account| {
                    !diagnostic
                        && (affinity_mode == AccountAffinity::Strict || pinned_account.is_some())
                        && queue_policy.max_waiting > 0
                        && wait_candidates.contains(account)
                });
                if let Some(preferred) = preferred_wait {
                    wait_candidates.retain(|account| account == preferred);
                }
                let capacity = AccountSelector.capacity_snapshot(&candidates, &context);
                let selection = affinity.apply_preference(
                    selection,
                    &candidates,
                    &context,
                    &excluded,
                    follow_account,
                )?;
                // 软亲和只等待本地容量，策略排除不能被当作繁忙账号恢复
                let selection = selection.filter(|selection| {
                    preferred_wait.is_none()
                        || selection.is_policy_choice()
                        || !matches!(
                            selection.preferred(),
                            PreferredAccountSelection::Blocked(
                                AccountSchedulingBlocker::ConcurrencyLimit
                            )
                        )
                });
                request.attempt.trace().account_selection(
                    &candidates,
                    &context,
                    selection.as_ref(),
                );
                // 缓存候选只用于健康绑定命中；需要分流或等待时先刷新完整池
                if projection.is_some()
                    && selection.is_none_or(|selection| {
                        Some(selection.candidate().account.id()) != projected_account
                    })
                {
                    if let Some(key) = projection_key.as_ref() {
                        self.scheduling_projection.invalidate(key);
                    }
                    refresh_candidates = true;
                    continue 'capacity;
                }
                let Some(selection) = selection else {
                    if let Some(account) = follow_account {
                        // 如果整个候选池共用本请求已排除的入口，等待根线程迁移也没有可用出口
                        if !candidates.is_empty()
                            && candidates.iter().all(|candidate| {
                                request
                                    .attempt
                                    .excludes_proxy(candidate.account.outbound_proxy())
                            })
                        {
                            return Err(CredentialSelectionError::NoEligibleCredential);
                        }
                        // 冷却、排除、停用或当前账号不在本次范围时也只等待根线程恢复或迁移
                        waiting
                            .wait(std::slice::from_ref(account))
                            .await
                            .map_err(binding_wait_error)?;
                        continue 'capacity;
                    }
                    if !diagnostic && queue_policy.max_waiting > 0 && !wait_candidates.is_empty() {
                        AccountSelector
                            .wait_for_capacity(
                                &mut waiting,
                                &wait_candidates,
                                &candidates,
                                &context,
                            )
                            .await
                            .map_err(|error| {
                                tracing::info!(
                                    request_id = request.attempt.request_id().as_str(),
                                    queue_layer = "account",
                                    queue_wait_ms = waiting.elapsed().as_millis() as u64,
                                    reason = %error,
                                    "OpenAI 账号排队请求被拒绝"
                                );
                                CredentialSelectionError::QueueRejected(error)
                            })?;
                        continue 'capacity;
                    }
                    return Err(no_candidate_error(
                        &candidates,
                        &context,
                        &model_rate_limited_accounts,
                        shortest_retry,
                        !wait_candidates.is_empty(),
                        websocket_rejected,
                        session_exclusions,
                    ));
                };
                affinity.observe_preferred_selection(selection.preferred());
                let selected = selection.candidate();
                let Some((account, runtime)) = self
                    .reload_for_lease(
                        request.attempt,
                        selected,
                        &mut context,
                        projection_key.as_ref(),
                        &mut snapshot_retries,
                    )
                    .await?
                else {
                    refresh_candidates = true;
                    continue 'capacity;
                };
                // 凭据重读和插件选号都可能挂起，取得租约前再次让位于新队首
                if !waiting.can_try(account.id()) {
                    busy_accounts.insert(account.id().clone());
                    continue;
                }
                let allows_account_state_mutation =
                    eligibility.allows_account_state_mutation(account.enabled());
                let guard = match self
                    .leases
                    .try_acquire(ProviderLeaseRequest::Scheduling(
                        ProviderSchedulingLeaseRequest::new(
                            self.provider_kind.clone(),
                            account.id().clone(),
                            account.revision(),
                            context.concurrency_limit(selected),
                            request.attempt.deadline(),
                        )
                        .with_metadata(request.attempt.lease_metadata())
                        .with_concurrency_pool(concurrency_pool)
                        .with_cancellation(request.attempt.cancellation().clone()),
                    ))
                    .await?
                {
                    ProviderLeaseAcquisition::Busy { retry_after } => {
                        if projection.is_some() {
                            if let Some(key) = projection_key.as_ref() {
                                self.scheduling_projection.invalidate(key);
                            }
                            refresh_candidates = true;
                            continue 'capacity;
                        }
                        if preferred_wait != Some(account.id()) {
                            affinity.observe_lease_busy(account.id());
                        }
                        shortest_retry = minimum_duration(shortest_retry, retry_after);
                        busy_accounts.insert(account.id().clone());
                        continue;
                    }
                    ProviderLeaseAcquisition::Acquired(guard) => guard,
                };
                let mut binding_account = image_primary_to_keep.unwrap_or(account.id());
                if affinity_mode == AccountAffinity::Preferred
                    && !binding_off_shift
                    && let Some(primary) = binding.as_ref()
                    && (primary.account_id() == account.id()
                        || pinned_account.is_some()
                        || !self
                            .preferred_primary_needs_migration(primary, queue_policy.timeout)
                            .await?)
                {
                    binding_account = primary.account_id();
                }
                let claim = binding_key.map(|key| ProviderSessionClaim {
                    key,
                    expected: binding.as_ref(),
                    account: binding_account,
                    ttl: policy.session_affinity_ttl(),
                });
                // 插件委托与普通内置选号共享轮询，显式选择、亲和命中及等待不消耗位置
                let admission = match assignment_cursor {
                    Some(cursor)
                        if !selection.is_policy_choice()
                            && selection.preferred() != PreferredAccountSelection::Hit =>
                    {
                        Some(ProviderAccountAdmission::RoundRobin {
                            client_key,
                            cursor,
                            session: claim,
                        })
                    }
                    _ => claim.map(ProviderAccountAdmission::Session),
                };
                if let Some(admission) = admission
                    && !self
                        .admit_selected_account(
                            admission,
                            cache_preference && affinity_mode == AccountAffinity::Preferred,
                            request.attempt,
                            queue_rejection,
                        )
                        .await?
                {
                    guard.release().await?;
                    if request.attempt.deadline().is_elapsed() {
                        return Err(CredentialSelectionError::AccountSnapshotChanged);
                    }
                    continue 'capacity;
                }
                let affinity_telemetry = affinity.telemetry(account.id(), cache_preference);
                let affinity_observation = request.session_affinity_observation;
                tracing::info!(
                    request_id = %request.attempt.request_id(),
                    attempt_index = request.attempt.attempt_index().get(),
                    rotation_strategy = policy.strategy().as_str(),
                    account_id = %account.id(),
                    affinity_hit = affinity_telemetry.affinity_hit,
                    escape_reason = affinity_telemetry
                        .escape_reason
                        .map_or("", AffinityEscapeReason::as_str),
                    account_switch = affinity_telemetry.account_switch,
                    affinity_key_hash = affinity_observation
                        .map_or("", CodexSessionAffinity::key_hash),
                    affinity_anchor_source = affinity_observation
                        .map_or("", CodexSessionAffinity::anchor_source),
                    affinity_anchor = affinity_observation
                        .map_or("", CodexSessionAffinity::anchor),
                    session_id = affinity_observation
                        .and_then(CodexSessionAffinity::session_id)
                        .unwrap_or(""),
                    session_id_present = affinity_observation
                        .is_some_and(CodexSessionAffinity::session_id_present),
                    "OpenAI account selected"
                );
                let cookies = runtime
                    .cookies
                    .into_iter()
                    .filter(|cookie| {
                        cookie
                            .expires_at
                            .is_none_or(|expires| expires > chrono::Utc::now())
                            && self.cookie_policy.may_replay(
                                request.request_url,
                                &cookie.domain,
                                &cookie.path,
                                cookie.host_only,
                                cookie.secure,
                            )
                    })
                    .collect();
                if !waiting.elapsed().is_zero() {
                    request.attempt.trace().record(
                        "account.queue.acquired",
                        serde_json::json!({"waitMs": waiting.elapsed().as_millis() as u64}),
                    );
                }
                return Ok(CodexCredentialLease {
                    // 在途请求持有所选账号的已确认正文，不因后续 Cookie 写回丢掉本轮档位
                    catalog: catalog_snapshot
                        .as_ref()
                        .and_then(|s| s.account_content(&account)),
                    installation_id: runtime.installation_id,
                    transport: runtime.transport,
                    account,
                    authentication: runtime.authentication,
                    cookies,
                    cyber_policy_scope,
                    allows_account_state_mutation,
                    affinity_telemetry,
                    admitted_session: binding_key.filter(|_| !cache_preference).cloned(),
                    capacity: capacity.map(AccountCapacitySnapshot::with_acquired_request),
                    guard,
                });
            }
        }
    }

    pub(crate) async fn record_model_cooldown(
        &self,
        cooldown: ProviderScopedCooldown,
    ) -> Result<(), ProviderStoreError> {
        self.cooldowns.put_scoped_if_later(cooldown).await?;
        Ok(())
    }

    pub(crate) async fn remember_turn(
        &self,
        turn: &ProviderSessionAffinityKey,
        session: &CodexSessionAffinity,
        session_ttl: Duration,
    ) -> Result<(), CredentialSelectionError> {
        let mut alias = session.alias_record();
        if session.turn_alias().is_none()
            && let Some(existing) = self.session_for_turn(turn).await?
        {
            // 同一轮次可能保存在线程键下；复验会话与权限后续期原记录，不能因格式不同改写归属
            if existing.key() != session.key() || existing.follow_only() != session.follow_only() {
                return Err(CredentialSelectionError::SessionBound(Box::new(
                    CredentialSelectionError::NoEligibleCredential,
                )));
            }
            alias = existing.alias_record();
        }
        let applied = tokio::time::timeout(
            SESSION_AFFINITY_TIMEOUT,
            self.session_affinity
                .bind_alias(&self.provider_kind, turn, &alias, session_ttl),
        )
        .await
        .map_err(binding_store_error)?
        .map_err(binding_store_error)?;
        if !applied {
            return Err(CredentialSelectionError::SessionBound(Box::new(
                CredentialSelectionError::NoEligibleCredential,
            )));
        }
        Ok(())
    }

    pub(crate) async fn session_for_turn(
        &self,
        turn: &ProviderSessionAffinityKey,
    ) -> Result<Option<CodexSessionAffinity>, CredentialSelectionError> {
        tokio::time::timeout(
            SESSION_AFFINITY_TIMEOUT,
            self.session_affinity.load_alias(&self.provider_kind, turn),
        )
        .await
        .map_err(binding_store_error)?
        .map_err(binding_store_error)
        .map(|alias| alias.map(|alias| CodexSessionAffinity::from_turn_alias(turn.clone(), alias)))
    }

    pub(crate) async fn lookup_session_affinity(
        &self,
        key: &ProviderSessionAffinityKey,
    ) -> Result<Option<ProviderSessionBinding>, CredentialSelectionError> {
        tokio::time::timeout(
            SESSION_AFFINITY_TIMEOUT,
            self.session_affinity.load(&self.provider_kind, key),
        )
        .await
        .map_err(binding_store_error)?
        .map_err(binding_store_error)
    }

    async fn admit_selected_account(
        &self,
        admission: ProviderAccountAdmission<'_>,
        optional_cache_binding: bool,
        attempt: &AttemptContext,
        queue_rejection: Option<QueueRejection>,
    ) -> Result<bool, CredentialSelectionError> {
        let claim = admission.session();
        match self.admit_account(admission).await {
            Ok(false) => return Ok(false),
            Err(error) if optional_cache_binding && claim.is_some() => {
                tracing::warn!(%error, "OpenAI cache preference update unavailable");
                // 缓存偏好允许丢失，实际的轮询分配仍须占用该位置
                return match admission {
                    ProviderAccountAdmission::RoundRobin {
                        client_key, cursor, ..
                    } => {
                        self.admit_account(ProviderAccountAdmission::RoundRobin {
                            client_key,
                            cursor,
                            session: None,
                        })
                        .await
                    }
                    ProviderAccountAdmission::Session(_) => Ok(true),
                };
            }
            Err(error) => return Err(error),
            Ok(true) => {}
        }
        if let (Some(reason), Some(claim)) = (queue_rejection, claim)
            && let Some(previous) = claim.expected
            && previous.account_id() != claim.account
        {
            tracing::info!(
                request_id = %attempt.request_id(),
                attempt_index = attempt.attempt_index().get(),
                reason = %reason,
                from_account_id = %previous.account_id(),
                to_account_id = %claim.account,
                "OpenAI 账号排队失败后已迁移绑定"
            );
            attempt.trace().record_evidence(
                "account.binding.migrated",
                serde_json::json!({
                    "reason": reason.to_string(),
                    "fromAccountId": previous.account_id().as_str(),
                    "toAccountId": claim.account.as_str(),
                }),
            );
        }
        Ok(true)
    }

    async fn admit_account(
        &self,
        admission: ProviderAccountAdmission<'_>,
    ) -> Result<bool, CredentialSelectionError> {
        let result = tokio::time::timeout(
            SESSION_AFFINITY_TIMEOUT,
            self.session_affinity
                .admit_account(&self.provider_kind, admission),
        )
        .await
        .unwrap_or_else(|source| {
            Err(ProviderStoreError::caused_by(
                gateway_core::provider_ports::ProviderStoreErrorKind::Unavailable,
                "admit provider account",
                source,
            ))
        });
        if admission.session().is_some() {
            result.map_err(binding_store_error)
        } else {
            result.map_err(Into::into)
        }
    }

    /// 只按账号整体的当前事实迁移主绑定，临时容量和单模型限制仍允许恢复热缓存
    async fn preferred_primary_needs_migration(
        &self,
        binding: &ProviderSessionBinding,
        recovery_window: Duration,
    ) -> Result<bool, CredentialSelectionError> {
        let Some(account) = self
            .repository
            .store()
            .get_account(binding.account_id())
            .await
            .map_err(|source| CredentialSelectionError::Store(ErrorSource::new(source)))?
        else {
            return Ok(true);
        };
        if !account.enabled()
            || account.provider() != &self.provider_kind
            || matches!(
                account.credential_state(),
                CredentialState::Expired | CredentialState::Banned | CredentialState::Invalid
            )
        {
            return Ok(true);
        }
        let now = SystemTime::now();
        // 接近 reset 时保留主账号，并给已到 reset 的额度复核同长度的恢复宽限
        Ok(account.quota().is_exhausted()
            && account.quota().reset_at().is_none_or(|reset| {
                reset
                    .duration_since(now)
                    .unwrap_or_else(|error| error.duration())
                    > recovery_window
            }))
    }

    async fn prepare_cyber_policy_scope(
        &self,
        key: Option<&ProviderSessionAffinityKey>,
    ) -> Option<CodexCyberPolicyScope> {
        let key = key?.clone();
        let state = match tokio::time::timeout(
            CYBER_POLICY_TIMEOUT,
            self.session_exclusions.load(&self.provider_kind, &key),
        )
        .await
        {
            Ok(Ok(state)) => state,
            Ok(Err(error)) => {
                tracing::warn!(error = %error, "OpenAI cyber policy state read failed open");
                None
            }
            Err(_) => {
                tracing::warn!(
                    timeout_ms = CYBER_POLICY_TIMEOUT.as_millis(),
                    "OpenAI cyber policy state read timed out"
                );
                None
            }
        };
        Some(CodexCyberPolicyScope { key, state })
    }

    pub(crate) async fn record_cyber_policy_failure(
        &self,
        scope: Option<&CodexCyberPolicyScope>,
        account: &ProviderAccount,
    ) {
        let Some(scope) = scope else {
            return;
        };
        match tokio::time::timeout(
            CYBER_POLICY_TIMEOUT,
            self.session_exclusions.record_failure(
                &self.provider_kind,
                &scope.key,
                account.id(),
                CYBER_POLICY_SESSION_TTL,
            ),
        )
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                tracing::warn!(
                    account_id = %account.id(),
                    error = %error,
                    "OpenAI cyber policy exclusion write failed open"
                );
            }
            Err(_) => {
                tracing::warn!(
                    account_id = %account.id(),
                    timeout_ms = CYBER_POLICY_TIMEOUT.as_millis(),
                    "OpenAI cyber policy exclusion write timed out"
                );
            }
        }
    }

    pub(crate) async fn observe_cyber_policy_success(&self, scope: Option<&CodexCyberPolicyScope>) {
        let Some(scope) = scope.filter(|scope| scope.state.is_some()) else {
            return;
        };
        let Some(state) = scope.state.as_ref() else {
            return;
        };
        match tokio::time::timeout(
            CYBER_POLICY_TIMEOUT,
            self.session_exclusions
                .clear(&self.provider_kind, &scope.key, state.revision()),
        )
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                tracing::warn!(error = %error, "OpenAI cyber policy exclusion clear failed open");
            }
            Err(_) => {
                tracing::warn!(
                    timeout_ms = CYBER_POLICY_TIMEOUT.as_millis(),
                    "OpenAI cyber policy exclusion clear timed out"
                );
            }
        }
    }

    pub async fn record_failure(
        &self,
        account: &ProviderAccount,
        authentication: &CodexRuntimeAuthentication,
        failure: CodexAccountFailure,
        message: Option<String>,
    ) -> Result<(), CredentialSelectionError> {
        let now = SystemTime::now();
        let message = message.filter(|value| !value.trim().is_empty());
        match failure {
            CodexAccountFailure::CredentialExpired => {
                self.record_credential_expiry(account, authentication, now, message)
                    .await
            }
            CodexAccountFailure::IdentityVerificationRequired => {
                self.apply_credential_state(
                    account,
                    CredentialState::Invalid,
                    AccountErrorReason::AccountUnverified,
                    now,
                    message,
                )
                .await
            }
            CodexAccountFailure::Banned => {
                self.apply_credential_state(
                    account,
                    CredentialState::Banned,
                    AccountErrorReason::AccountBanned,
                    now,
                    message,
                )
                .await
            }
            CodexAccountFailure::QuotaExhausted => self
                .quota
                .record_confirmed_exhaustion(
                    account,
                    QuotaState::exhausted(QuotaEvidence::PaymentRequired, now, None),
                )
                .await
                .map_err(|source| CredentialSelectionError::Store(ErrorSource::new(source))),
            CodexAccountFailure::SpendLimitExceeded => self
                .quota
                .record_confirmed_exhaustion(
                    account,
                    QuotaState::exhausted(QuotaEvidence::ProviderDenied, now, None),
                )
                .await
                .map_err(|source| CredentialSelectionError::Store(ErrorSource::new(source))),
            CodexAccountFailure::UsageLimitExhausted {
                reset_at,
                window_minutes,
            } => self
                .quota
                .record_confirmed_exhaustion(
                    account,
                    QuotaState::exhausted(QuotaEvidence::UsageLimitReached, now, reset_at)
                        .with_limit_window_minutes(window_minutes),
                )
                .await
                .map_err(|source| CredentialSelectionError::Store(ErrorSource::new(source))),
            // 429：临时限流只写运行时冷却，不改变凭据或额度事实
            CodexAccountFailure::RateLimited { retry_after } => {
                self.quota
                    .apply_rate_limit_429(account, retry_after, now)
                    .await
                    .map_err(|source| CredentialSelectionError::Store(ErrorSource::new(source)))?;
                Ok(())
            }
            // Cloudflare 挑战：内存退避表（记录风险计数），不写账号事实
            CodexAccountFailure::CloudflareChallenge { retry_after } => {
                let delay = self
                    .feedback()
                    .challenge_delay(account.id(), now, retry_after);
                let recovery = now
                    .checked_add(delay)
                    .map_or(CookieRecovery::Clear, CookieRecovery::ExpireAt);
                self.apply_cookie_recovery(account, recovery).await?;
                Ok(())
            }
            // Cloudflare 路径被封：连续超阈值才置 Invalid；否则内存退避
            CodexAccountFailure::CloudflarePathBlocked => {
                if self.feedback().path_block_reached_limit(account.id(), now) {
                    self.apply_credential_state(
                        account,
                        CredentialState::Invalid,
                        AccountErrorReason::CredentialInvalid,
                        now,
                        message,
                    )
                    .await?;
                }
                self.apply_cookie_recovery(account, CookieRecovery::Clear)
                    .await?;
                Ok(())
            }
        }
    }

    async fn record_credential_expiry(
        &self,
        sent: &ProviderAccount,
        authentication: &CodexRuntimeAuthentication,
        now: SystemTime,
        message: Option<String>,
    ) -> Result<(), CredentialSelectionError> {
        // 空闲时保持到期写入与恢复标记先于 RT exchange；租约忙也不能丢弃 401
        let _guard = if sent.has_refresh_token() && authentication.access_token().is_some() {
            self.credential_mutation_guard(sent).await?
        } else {
            None
        };
        let mut account = std::borrow::Cow::Borrowed(sent);
        for _ in 0..=MAX_ACCOUNT_SNAPSHOT_RETRIES {
            match self
                .apply_credential_expiry(&account, now, message.clone())
                .await
            {
                Ok(true) => return Ok(()),
                Ok(false) | Err(CredentialSelectionError::RevisionConflict(_)) => (),
                Err(error) => return Err(error),
            }
            // Cookie CAS 保留到期时间；若它先推进版本，只对仍是出站 AT 的新快照重试
            let Some(latest) = self
                .current_account_for_token(sent.id(), authentication)
                .await?
            else {
                return Ok(());
            };
            if latest.revision() == account.revision() {
                return Ok(());
            }
            account = std::borrow::Cow::Owned(latest);
        }
        Err(CredentialRepositoryError::RevisionConflict(None).into())
    }

    async fn apply_credential_expiry(
        &self,
        account: &ProviderAccount,
        now: SystemTime,
        message: Option<String>,
    ) -> Result<bool, CredentialSelectionError> {
        let expires_at = account.access_token_expires_at().filter(|_| {
            matches!(
                account.authentication_kind(),
                CODEX_AUTHENTICATION_KIND_OAUTH | super::SIWC
            ) && account.has_refresh_token()
        });
        let pending_refresh =
            expires_at.and_then(|_| self.feedback().pending_refresh(account.id(), now));
        if expires_at.is_some_and(|expiry| expiry > now)
            && pending_refresh.is_none_or(|rejected| rejected >= account.revision())
        {
            // 资源服务拒绝未到期的访问令牌不能证明 refresh token 失效
            // 让访问令牌到期并交给 OAuth 续期，条件写入不影响已轮换的凭据
            let expired = self
                .repository
                .store()
                .expire_access_token(account, now)
                .await
                .map_err(|source| CredentialSelectionError::Store(ErrorSource::new(source)))?;
            if !expired {
                return Ok(false);
            }
            self.feedback()
                .record_rejection(account.id(), account.revision(), now);
            tracing::info!(
                account_id = %account.id(),
                "OpenAI access token rejected before expiry; deferring to OAuth refresh"
            );
            return Ok(true);
        }
        let state = if expires_at.is_some_and(|expiry| expiry <= now)
            && refresh_recovery_deadline(expires_at).is_some_and(|deadline| deadline > now)
        {
            tracing::info!(
                account_id = %account.id(),
                access_token_expires_at = ?expires_at
                    .map(chrono::DateTime::<chrono::Utc>::from),
                recovery_deadline = ?refresh_recovery_deadline(expires_at)
                    .map(chrono::DateTime::<chrono::Utc>::from),
                "OpenAI access token expired; retaining account for bounded OAuth refresh recovery"
            );
            CredentialState::Ready
        } else {
            CredentialState::Expired
        };
        self.apply_credential_state(
            account,
            state,
            AccountErrorReason::AccessTokenExpired,
            now,
            message,
        )
        .await?;
        if let Some(rejected) = pending_refresh {
            self.feedback()
                .record_rejection(account.id(), rejected, now);
        }
        Ok(true)
    }

    async fn apply_credential_state(
        &self,
        account: &ProviderAccount,
        credential_state: CredentialState,
        error_reason: AccountErrorReason,
        observed_at: SystemTime,
        message: Option<String>,
    ) -> Result<(), CredentialSelectionError> {
        self.repository
            .apply_state_with_reason(
                account,
                credential_state,
                observed_at,
                Some(error_reason),
                message,
            )
            .await?;
        Ok(())
    }

    pub async fn record_success(
        &self,
        account: &ProviderAccount,
        sent_revision: CredentialRevision,
        authentication: &CodexRuntimeAuthentication,
    ) {
        let boundary = self
            .feedback()
            .success_boundary(account.id(), SystemTime::now());
        let Ok(current) = self.current_account(account.id()).await else {
            return;
        };
        if current.provider() != &self.provider_kind || !current.enabled() {
            return;
        }
        let same_revision = current.revision() == account.revision();
        if same_revision {
            self.restore_recoverable_account_state(&current).await;
        }
        let Some(through) = boundary else {
            return;
        };
        // Cookie 也会推进版本；版本不同时，只有出站 AT 仍在使用才承认这次成功
        if !same_revision
            && !matches!(
                self.current_account_for_token(account.id(), authentication)
                    .await,
                Ok(Some(_))
            )
        {
            return;
        }
        self.feedback()
            .confirm_success(account.id(), through, sent_revision);
    }

    async fn current_account_for_token(
        &self,
        account_id: &ProviderAccountId,
        authentication: &CodexRuntimeAuthentication,
    ) -> Result<Option<ProviderAccount>, CredentialSelectionError> {
        let Some(sent) = authentication.access_token() else {
            return Ok(None);
        };
        let loaded = self
            .repository
            .store()
            .load_current_credential(account_id)
            .await
            .map_err(|error| CredentialSelectionError::Store(ErrorSource::new(error)))?;
        let runtime = self.repository.decode_runtime_credential(&loaded)?;
        Ok((loaded.account.enabled()
            && runtime
                .authentication
                .access_token()
                .is_some_and(|token| token.expose_secret() == sent.expose_secret()))
        .then_some(loaded.account))
    }

    async fn restore_recoverable_account_state(&self, current: &ProviderAccount) {
        let observed_at = SystemTime::now();
        if current.credential_state() != CredentialState::Ready
            && let Err(error) = self
                .repository
                .apply_state(current, CredentialState::Ready, observed_at)
                .await
        {
            tracing::warn!(
                account_id = %current.id(),
                error = %error,
                "OpenAI credential recovery after successful upstream response failed"
            );
        }
        if let Err(error) = self
            .quota
            .record_successful_inference(current, observed_at)
            .await
        {
            tracing::warn!(
                account_id = %current.id(),
                error = %error,
                "OpenAI quota recovery after successful upstream response failed"
            );
        }
    }

    pub async fn current_account(
        &self,
        account_id: &ProviderAccountId,
    ) -> Result<ProviderAccount, CredentialSelectionError> {
        self.repository
            .store()
            .get_account(account_id)
            .await
            .map_err(|source| CredentialSelectionError::Store(ErrorSource::new(source)))?
            .ok_or(CredentialSelectionError::InvalidCredential(None))
    }

    pub async fn capture_response_cookies(
        &self,
        account: &ProviderAccount,
        response_origin: &Url,
        headers: &[String],
    ) -> Result<CodexCookieCaptureOutcome, CredentialSelectionError> {
        if account.authentication_kind() != CODEX_AUTHENTICATION_KIND_OAUTH {
            return Ok(CodexCookieCaptureOutcome {
                credential_revision: None,
                rejected: headers.len(),
            });
        }
        let parsed = self.cookie_policy.parse_response_headers(
            account.id().as_str(),
            account.revision().get(),
            response_origin,
            headers,
            chrono::Utc::now(),
        );
        if parsed.inputs.is_empty() {
            return Ok(CodexCookieCaptureOutcome {
                credential_revision: None,
                rejected: parsed.rejected,
            });
        }
        let Some(_guard) = self.credential_mutation_guard(account).await? else {
            // 刷新正在交换或提交 token，跳过可由后续响应再次捕获的 Cookie
            return Ok(CodexCookieCaptureOutcome {
                credential_revision: None,
                rejected: parsed.rejected,
            });
        };
        let mut data = self.repository.cookie_data(account).await?;
        let Some(cookies) = data.cookies_mut() else {
            return Ok(CodexCookieCaptureOutcome {
                credential_revision: None,
                rejected: headers.len(),
            });
        };
        for input in parsed.inputs {
            let scope = self.cookie_policy.validate_capture(
                &input.response_origin,
                input.domain_attribute.as_deref(),
                &input.name,
                &input.path,
            )?;
            cookies.retain(|cookie| {
                !(cookie.name == input.name
                    && cookie.domain == scope.domain
                    && cookie.path == input.path)
            });
            if !input.delete {
                cookies.push(CodexCookie {
                    name: input.name,
                    value: input.value.expose_secret().to_owned(),
                    domain: scope.domain,
                    path: input.path,
                    host_only: scope.host_only,
                    secure: input.secure,
                    expires_at: input.expires_at,
                });
            }
        }
        let revision = self.persist_cookie_data(data).await?;
        Ok(CodexCookieCaptureOutcome {
            credential_revision: Some(revision.get()),
            rejected: parsed.rejected,
        })
    }

    async fn persist_cookie_data(
        &self,
        data: CookieDataUpdate<'_>,
    ) -> Result<CredentialRevision, CredentialSelectionError> {
        let publication = self
            .catalog
            .begin_cookie_update(data.account())
            .map_err(|e| CredentialSelectionError::Store(ErrorSource::new(e)))?;
        let outcome = self.repository.compare_and_swap_cookie_data(data).await?;
        publication.committed(outcome);
        Ok(outcome.revision)
    }

    fn feedback(&self) -> std::sync::MutexGuard<'_, RecoveryFeedback> {
        self.recovery_feedback
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Cookie 写回不能推进正在交换 RT 的凭据版本
    async fn credential_mutation_guard(
        &self,
        account: &ProviderAccount,
    ) -> Result<Option<Box<dyn ProviderLeaseGuard>>, CredentialSelectionError> {
        match self
            .leases
            .try_acquire(ProviderLeaseRequest::Refresh(
                ProviderRefreshLeaseRequest::new(account.id().clone(), account.revision()),
            ))
            .await
            .map_err(|source| CredentialSelectionError::Store(ErrorSource::new(source)))?
        {
            ProviderLeaseAcquisition::Acquired(guard) => Ok(Some(guard)),
            ProviderLeaseAcquisition::Busy { .. } => Ok(None),
        }
    }

    async fn apply_cookie_recovery(
        &self,
        account: &ProviderAccount,
        recovery: CookieRecovery,
    ) -> Result<(), CredentialSelectionError> {
        let Some(_guard) = self.credential_mutation_guard(account).await? else {
            return Ok(());
        };
        let mut data = self.repository.cookie_data(account).await?;
        let Some(cookies) = data.cookies_mut() else {
            return Ok(());
        };
        if cookies.is_empty() {
            return Ok(());
        }
        match recovery {
            CookieRecovery::ExpireAt(expires_at) => {
                let expires_at = chrono::DateTime::<chrono::Utc>::from(expires_at);
                for cookie in cookies {
                    cookie.expires_at = Some(
                        cookie
                            .expires_at
                            .map_or(expires_at, |current| current.min(expires_at)),
                    );
                }
            }
            CookieRecovery::Clear => cookies.clear(),
        }
        self.persist_cookie_data(data).await?;
        Ok(())
    }
}

fn binding_store_error(
    source: impl std::error::Error + Send + Sync + 'static,
) -> CredentialSelectionError {
    CredentialSelectionError::SessionBound(Box::new(CredentialSelectionError::Store(
        ErrorSource::new(source),
    )))
}

impl fmt::Debug for CodexCredentialSelector {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CodexCredentialSelector")
            .field("repository", &"ProviderAccountStore")
            .field("leases", &"ProviderLeasePort")
            .field("quota", &"CodexCredentialQuotaService")
            .field("cookie_policy", &self.cookie_policy)
            .finish()
    }
}

pub struct CodexCredentialLease {
    catalog: Option<Arc<CatalogContent>>,
    transport: super::ResponsesTransport,
    account: ProviderAccount,
    authentication: CodexRuntimeAuthentication,
    cookies: Vec<RuntimeCodexCookie>,
    installation_id: String,
    cyber_policy_scope: Option<CodexCyberPolicyScope>,
    allows_account_state_mutation: bool,
    affinity_telemetry: AffinityTelemetry,
    // 已准入请求允许完成；只有中间件改变会话身份时才需要再次认领
    admitted_session: Option<ProviderSessionAffinityKey>,
    capacity: Option<AccountCapacitySnapshot>,
    guard: Box<dyn ProviderLeaseGuard>,
}

impl CodexCredentialLease {
    pub(crate) fn advertises_standard_cyber(&self, model: &UpstreamModelId) -> bool {
        self.catalog
            .as_ref()
            .and_then(|catalog| catalog.model(model))
            .is_some_and(crate::transport::CodexCatalogModel::supports_standard_cyber)
    }

    pub(crate) fn advertises_tier(&self, model: &UpstreamModelId, tier: &str) -> bool {
        self.catalog
            .as_ref()
            .and_then(|c| c.model(model))
            .is_some_and(|entry| {
                entry
                    .metadata()
                    .service_tiers()
                    .iter()
                    .any(|item| item.id() == tier)
            })
    }

    pub(crate) fn lowest_reasoning_effort(&self, model: &UpstreamModelId) -> Option<&'static str> {
        let entry = self
            .catalog
            .as_ref()
            .and_then(|catalog| catalog.model(model));
        // SIWC 的标准模型列表可能只有 ID。主动探测显式请求关闭推理，不能依赖模型默认档
        let Some(entry) = entry.filter(|entry| {
            entry.capabilities().reasoning()
                != crate::transport::CodexCatalogCapabilityEvidence::Unknown
        }) else {
            return Some("none");
        };
        // 目录顺序不代表推理成本，明确不支持推理的模型不发送该参数
        let levels = entry.capabilities().reasoning_efforts();
        [
            "none",
            "minimal",
            "low",
            "medium",
            "high",
            "xhigh",
            "max",
            "ultra",
            "persistent",
        ]
        .into_iter()
        .find(|effort| levels.iter().any(|level| level == effort))
    }

    pub(crate) fn should_replace_none_with_low(&self, model: &UpstreamModelId) -> bool {
        self.catalog
            .as_ref()
            .and_then(|c| c.model(model))
            .is_some_and(|entry| {
                let levels = entry.capabilities().reasoning_efforts();
                levels.iter().any(|level| level == "low")
                    && !levels.iter().any(|level| level == "none")
            })
    }

    pub(crate) fn messages_model_capabilities(
        &self,
        model: &UpstreamModelId,
    ) -> Option<gateway_protocol::anthropic::MessagesModelCapabilities> {
        self.catalog
            .as_ref()?
            .model(model)?
            .messages_capabilities()
            .cloned()
    }

    pub(crate) async fn release(self) -> Result<(), CredentialSelectionError> {
        Ok(self.guard.release().await?)
    }

    pub(crate) const fn transport(&self) -> super::ResponsesTransport {
        self.transport
    }

    #[must_use]
    pub const fn account(&self) -> &ProviderAccount {
        &self.account
    }

    #[must_use]
    pub const fn account_id(&self) -> &ProviderAccountId {
        self.account.id()
    }

    #[must_use]
    pub const fn authentication(&self) -> &CodexRuntimeAuthentication {
        &self.authentication
    }

    #[must_use]
    pub fn cookies(&self) -> &[RuntimeCodexCookie] {
        &self.cookies
    }

    #[must_use]
    pub fn installation_id(&self) -> &str {
        &self.installation_id
    }

    #[must_use]
    pub(crate) const fn cyber_policy_scope(&self) -> Option<&CodexCyberPolicyScope> {
        self.cyber_policy_scope.as_ref()
    }

    /// 租约保留本次选号的回写权限，覆盖成功、失败与流式反馈
    #[must_use]
    pub(crate) const fn allows_account_state_mutation(&self) -> bool {
        self.allows_account_state_mutation
    }

    #[must_use]
    pub const fn affinity_hit(&self) -> bool {
        self.affinity_telemetry.affinity_hit
    }

    #[must_use]
    pub const fn escape_reason(&self) -> Option<&'static str> {
        match self.affinity_telemetry.escape_reason {
            Some(reason) => Some(reason.as_str()),
            None => None,
        }
    }

    #[must_use]
    pub const fn account_switch(&self) -> bool {
        self.affinity_telemetry.account_switch
    }

    #[must_use]
    pub const fn capacity_snapshot(&self) -> Option<AccountCapacitySnapshot> {
        self.capacity
    }
}

impl fmt::Debug for CodexCredentialLease {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CodexCredentialLease")
            .field("account", &self.account)
            .field("authentication", &"<redacted>")
            .field("cookies", &self.cookies)
            .field("installation_id", &"<pseudonymous>")
            .finish()
    }
}

fn no_candidate_error(
    candidates: &[AccountCandidate],
    context: &AccountSelectionContext,
    model_rate_limited_accounts: &BTreeSet<ProviderAccountId>,
    shortest_retry: Option<Duration>,
    has_wait_candidates: bool,
    websocket_rejected: bool,
    session_exclusions: Option<&ProviderSessionExclusions>,
) -> CredentialSelectionError {
    // 仅本轮仍在范围内的原生模型限流提供等待提示
    let remaining = candidates
        .iter()
        .filter(|candidate| !context.excluded_accounts.contains(candidate.account.id()));
    let cooldown_retry = remaining
        .clone()
        .filter(|candidate| model_rate_limited_accounts.contains(candidate.account.id()))
        .filter(|candidate| {
            context
                .account_scope
                .as_ref()
                .is_none_or(|scope| scope.allows(candidate.account.id()))
        })
        .filter(|candidate| {
            candidate
                .account
                .status_projection(context.now, candidate.signals.cooldown)
                .status
                == AccountStatus::RateLimited
        })
        .filter_map(|candidate| candidate.signals.cooldown)
        .filter(|cooldown| cooldown.kind == AccountCooldownKind::RateLimit)
        .filter_map(|cooldown| cooldown.until.duration_since(context.now).ok())
        .min();
    let shortest_retry = minimum_duration(shortest_retry, cooldown_retry);
    if has_wait_candidates || shortest_retry.is_some() {
        return CredentialSelectionError::CapacityUnavailable {
            retry_after: shortest_retry,
        };
    }
    // 空池和策略排除不能判成额度耗尽
    let mut statuses = remaining.map(|candidate| {
        let cooldown = candidate.signals.cooldown;
        let status = candidate
            .account
            .status_projection(context.now, cooldown)
            .status;
        if status == AccountStatus::RateLimited
            && cooldown.is_some_and(|state| state.kind == AccountCooldownKind::ModelQuotaProbe)
        {
            AccountStatus::QuotaExhausted
        } else {
            status
        }
    });
    let quota_exhausted = !context.eligibility.bypasses_local_eligibility()
        && statuses.next() == Some(AccountStatus::QuotaExhausted)
        && statuses.all(|status| status == AccountStatus::QuotaExhausted);
    if quota_exhausted && !websocket_rejected {
        CredentialSelectionError::QuotaExhausted
    } else if session_exclusions.is_some_and(|state| {
        !candidates.is_empty()
            && candidates
                .iter()
                .all(|candidate| state.excluded_accounts().contains(candidate.account.id()))
    }) {
        // 仅明确的会话策略排除使用此分类，空池、传输和容量失败保持原分类
        CredentialSelectionError::SessionPolicyRestricted
    } else if websocket_rejected {
        CredentialSelectionError::WebSocketUnavailable { quota_exhausted }
    } else {
        CredentialSelectionError::NoEligibleCredential
    }
}

fn retry_account_snapshot(
    attempt: &AttemptContext,
    account: &ProviderAccount,
    retries: &mut u32,
) -> Result<(), CredentialSelectionError> {
    let retry = *retries < MAX_ACCOUNT_SNAPSHOT_RETRIES;
    if retry {
        *retries += 1;
    }
    attempt.trace().record(
        "account.snapshot_conflict",
        serde_json::json!({
            "accountId": account.id().as_str(),
            "credentialRevision": account.revision().get(),
            "retry": retry,
            "retryCount": *retries,
            "maxRetries": MAX_ACCOUNT_SNAPSHOT_RETRIES,
        }),
    );
    if retry {
        Ok(())
    } else {
        Err(CredentialSelectionError::AccountSnapshotChanged)
    }
}

#[derive(Debug, Error)]
pub enum CredentialSelectionError {
    #[error("request was cancelled")]
    Cancelled,
    #[error("session account changed during native continuation")]
    ContinuationOwnerChanged,
    #[error("session account binding cannot be bypassed: {0}")]
    SessionBound(#[source] Box<CredentialSelectionError>),
    #[error(transparent)]
    QueueRejected(#[from] QueueRejection),
    #[error("{0} Timed out waiting for the session to switch accounts.")]
    IneligibleSessionAccountTimeout(&'static str),
    #[error("no eligible Codex account")]
    NoEligibleCredential,
    #[error(
        "no available WebSocket account; compatible account quota exhausted: {quota_exhausted}"
    )]
    WebSocketUnavailable { quota_exhausted: bool },
    #[error("upstream safety policy temporarily excludes accounts for this session")]
    SessionPolicyRestricted,
    #[error("all eligible Codex accounts have exhausted their quota")]
    QuotaExhausted,
    #[error("Codex account capacity is unavailable")]
    CapacityUnavailable { retry_after: Option<Duration> },
    #[error("Codex account data is invalid")]
    InvalidCredential(#[source] Option<ErrorSource>),
    #[error("Codex account changed repeatedly during selection")]
    AccountSnapshotChanged,
    #[error("Codex credential revision conflict")]
    RevisionConflict(#[source] ErrorSource),
    #[error("Codex account store is unavailable")]
    Store(#[source] ErrorSource),
    #[error("Codex account lease runtime is unavailable")]
    Coordinator(#[source] ProviderStoreError),
    #[error("Codex Cookie policy rejected the value")]
    CookiePolicy(#[source] super::cookie::CookiePolicyError),
    #[error("account scheduling policy left no selectable account")]
    PolicyFiltered,
    #[error("account scheduling policy rejected the request")]
    PolicyRejected,
    #[error("account scheduling policy is unavailable")]
    PolicyUnavailable,
}

impl From<CredentialRepositoryError> for CredentialSelectionError {
    fn from(error: CredentialRepositoryError) -> Self {
        match &error {
            CredentialRepositoryError::InvalidCredentialData(_) => {
                Self::InvalidCredential(Some(ErrorSource::new(error)))
            }
            CredentialRepositoryError::RevisionConflict(_) => {
                Self::RevisionConflict(ErrorSource::new(error))
            }
            CredentialRepositoryError::Store(_) => Self::Store(ErrorSource::new(error)),
        }
    }
}

impl From<ProviderStoreError> for CredentialSelectionError {
    fn from(error: ProviderStoreError) -> Self {
        Self::Coordinator(error)
    }
}

impl From<super::cookie::CookiePolicyError> for CredentialSelectionError {
    fn from(error: super::cookie::CookiePolicyError) -> Self {
        Self::CookiePolicy(error)
    }
}

fn minimum_duration(current: Option<Duration>, candidate: Option<Duration>) -> Option<Duration> {
    match (current, candidate) {
        (Some(current), Some(candidate)) => Some(current.min(candidate)),
        (Some(current), None) => Some(current),
        (None, candidate) => candidate,
    }
}
