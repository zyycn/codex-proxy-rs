//! OpenAI 账号候选读取、亲和排队与调度租约准入

use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use gateway_core::account::{
    AccountAffinity, AccountCandidate, AccountCapacitySnapshot, AccountCooldown,
    AccountCooldownKind, AccountQuotaSignals, AccountRelation, AccountRuntimeSignals,
    AccountSchedulingBlocker, AccountSelection, AccountSelectionContext, AccountSelectionPolicy,
    AccountSelector, AccountStatus, PreferredAccountSelection, ProviderAccount, ProviderAccountId,
    QuotaState, RotationStrategy,
};
use gateway_core::concurrency::{
    CapacityWait, ConcurrencyQueuePolicy, QueueRejection, WaitPriority,
};
use gateway_core::engine::{
    AttemptContext, ClientReplayTrigger, ContinuationAttempt,
    policy::{AccountPolicyError, AccountScheduleOwnership},
};
use gateway_core::error::ErrorSource;
use gateway_core::provider_ports::{
    ProviderAccountAdmission, ProviderConcurrencyPool, ProviderCooldownScope,
    ProviderLeaseAcquisition, ProviderLeaseGuard, ProviderLeaseRequest,
    ProviderSchedulingLeaseRequest, ProviderSessionAffinityKey, ProviderSessionBinding,
    ProviderSessionClaim, ProviderSessionExclusions, ProviderStoreError, session_migration_blocked,
};
use gateway_core::routing::{FrozenAccountScope, ProviderKind, UpstreamModelId};
use gateway_protocol::request::Daybreak;
use url::Url;

use super::{
    CYBER_POLICY_TIMEOUT, CodexCredentialSelector, CodexCyberPolicyScope, CredentialSelectionError,
    MAX_ACCOUNT_SNAPSHOT_RETRIES,
};
use crate::credential::affinity::CodexSessionAffinity;
use crate::credential::api_key::ApiKeyProtocol;
use crate::credential::catalog::CatalogContent;
use crate::credential::codec::{CodexRuntimeAuthentication, CodexRuntimeCredential};
use crate::credential::eligibility::{
    CandidateRequirements, CandidateRoute, CodexSelectionModel, NativeProtocol,
    uses_model_allowlist,
};
use crate::credential::repository::CredentialRepositoryError;
use crate::credential::scheduling_projection::SchedulingProjectionKey;
use crate::credential::types::{CODEX_AUTHENTICATION_KIND_OAUTH, RuntimeCodexCookie};
use crate::credential::{
    CODEX_AUTHENTICATION_KIND_API_KEY, ResponsesTransport, SESSION_AFFINITY_TIMEOUT,
};

// 限制一次资格复核持有的凭据数量，最终入选账号仍单独重读
const TRANSPORT_CHECK_BATCH: usize = 128;

struct CreditProbe {
    account: ProviderAccount,
    snapshot_at: SystemTime,
}

struct TransportCheck {
    index: usize,
    protocol: Option<ApiKeyProtocol>,
}

const PLANNED_RESET_LOOKUP_TIMEOUT: Duration = Duration::from_millis(50);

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
    pub requires_websocket: bool,
    pub guardian: bool,
    pub daybreak: Option<Daybreak>,
}

struct CredentialSelectionInput<'a> {
    daybreak: Option<Daybreak>,
    native_protocol: NativeProtocol,
    managed_upstream: bool,
    requires_websocket: bool,
    request_url: &'a Url,
    attempt: &'a AttemptContext,
    session_affinity_key: Option<&'a ProviderSessionAffinityKey>,
    session_affinity_observation: Option<&'a CodexSessionAffinity>,
    /// Codex Guardian 自动审批请求；仅在配置独立额度时使用审批容量池
    guardian: bool,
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
            PreferredAccountSelection::OverriddenByPolicy
            | PreferredAccountSelection::Blocked(AccountSchedulingBlocker::PolicyDelay) => {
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
        selection_hint: bool,
    ) -> AffinityTelemetry {
        AffinityTelemetry {
            affinity_hit: self.preferred_account() == Some(selected_account),
            escape_reason: match self {
                Self::Escaped(_, reason) => Some(*reason),
                _ => None,
            },
            // 仅凭选号提示分流时，客户端的轮次状态仍没有已知归属
            account_relation: AccountRelation::from_binding(
                self.bound_account().filter(|_| !selection_hint),
                selected_account,
            ),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct AffinityTelemetry {
    affinity_hit: bool,
    escape_reason: Option<AffinityEscapeReason>,
    account_relation: AccountRelation,
}

/// 一次尝试的固定归属跨排队周期不变，会话绑定和候选资格每轮重新判断
struct AccountConstraints<'a> {
    attempt: &'a AttemptContext,
    continuation_account: Option<&'a ProviderAccountId>,
    resource_account: Option<&'a ProviderAccountId>,
}

impl<'a> AccountConstraints<'a> {
    fn resolve(
        attempt: &'a AttemptContext,
        provider: &ProviderKind,
        model: CodexSelectionModel<'a>,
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
        // 已直传的文件和声音任务只能由创建账号访问，账号满载和重试均沿用固定归属
        let resource_account = match model {
            CodexSelectionModel::Media(_, owner, _) => owner,
            _ => None,
        };
        if attempt
            .required_account()
            .zip(continuation_account.or(resource_account))
            .is_some_and(|(required, owner)| required != owner)
        {
            return Err(CredentialSelectionError::NoEligibleCredential);
        }
        Ok(Self {
            attempt,
            continuation_account,
            resource_account,
        })
    }

    fn pinned_account(&self) -> Option<&'a ProviderAccountId> {
        self.attempt
            .required_account()
            .or(self.continuation_account)
            .or(self.resource_account)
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
        session_exclusions: Option<&ProviderSessionExclusions>,
    ) -> BTreeSet<ProviderAccountId> {
        let mut excluded = self.attempt.excluded_accounts().clone();
        if !self
            .attempt
            .account_eligibility()
            .bypasses_local_eligibility()
        {
            // 额度暂停由账号状态统一拦截，提前排除会掩盖同时发生的上游耗尽
            for candidate in candidates {
                if self
                    .attempt
                    .excludes_proxy(candidate.account.outbound_proxy())
                {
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
        excluded
    }
}

impl CodexCredentialSelector {
    pub async fn select(
        &self,
        request: &SelectCodexCredential<'_>,
    ) -> Result<CodexCredentialLease, CredentialSelectionError> {
        let input = CredentialSelectionInput {
            daybreak: None,
            managed_upstream: false,
            native_protocol: NativeProtocol::for_source(request.protocol),
            requires_websocket: false,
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
            requires_websocket: constraints.requires_websocket,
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
            requires_websocket: false,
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
                                | CredentialSelectionError::QuotaExhausted { .. }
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
                        | CredentialSelectionError::AdmissionUnavailable(_)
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
                    uses_model_allowlist(scope, id)
                        || adapter_model.is_some_and(|model| {
                            !matches!(
                                attempt.upstream_adapter_for_account(
                                    &self.provider_kind,
                                    model,
                                    id
                                ),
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
                    && cooldown.until() > SystemTime::now()
            }) {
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

    /// 只批量读取通过路由筛选且未命中协议缓存的账号，保留原候选顺序
    async fn check_transports(
        &self,
        request: &CredentialSelectionInput<'_>,
        accounts: &mut Vec<ProviderAccount>,
        checks: &[TransportCheck],
        pinned: bool,
    ) -> Result<bool, (CredentialRepositoryError, Option<usize>)> {
        if checks.is_empty() {
            return Ok(false);
        }
        let mut rejected = BTreeSet::new();
        let mut websocket_rejected = false;
        for batch in checks.chunks(TRANSPORT_CHECK_BATCH) {
            let (prefix, loaded, first_error) = if batch.len() == 1 {
                (batch, None, None)
            } else {
                let expected = batch
                    .iter()
                    .map(|check| {
                        let account = &accounts[check.index];
                        (account.id(), account.revision())
                    })
                    .collect::<Vec<_>>();
                let result = self
                    .repository
                    .store()
                    .load_credentials(&self.provider_kind, &expected)
                    .await
                    .map_err(|error| (CredentialRepositoryError::from(error), None))?;
                let prefix_len = result.loaded.len();
                let failure = match result.first_error {
                    Some(error) if prefix_len < batch.len() => {
                        Some((error, batch[prefix_len].index))
                    }
                    None if prefix_len == batch.len() => None,
                    _ => {
                        return Err((CredentialRepositoryError::InvalidCredentialData(None), None));
                    }
                };
                (&batch[..prefix_len], Some(result.loaded), failure)
            };
            // 前项可能在凭据版本不变时停用，按输入顺序复核同一次读取的快照再处理首错
            for (position, check) in prefix.iter().enumerate() {
                let account = &accounts[check.index];
                let credential = match &loaded {
                    Some(rows) => self
                        .repository
                        .decode_selected_credential(account, &rows[position]),
                    None => self
                        .repository
                        .reload_selected_credential(account)
                        .await
                        .map(|(_, runtime)| runtime),
                };
                let runtime = match credential {
                    Ok(runtime) => runtime,
                    // 非固定账号的损坏凭据不能阻断其余账号的传输资格检查
                    Err(CredentialRepositoryError::InvalidCredentialData(_)) if !pinned => {
                        rejected.insert(account.id().clone());
                        continue;
                    }
                    Err(error) => return Err((error, Some(check.index))),
                };
                let protocol = runtime.authentication.api_protocol();
                if check.protocol.is_some()
                    && account.authentication_kind() == CODEX_AUTHENTICATION_KIND_API_KEY
                {
                    self.endpoint_protocols
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .put(account.id().clone(), (account.revision(), protocol));
                }
                if check.protocol.is_some_and(|required| required != protocol) {
                    rejected.insert(account.id().clone());
                } else if request.requires_websocket
                    && runtime.transport == ResponsesTransport::Http
                {
                    // 仅记录基础状态正常的 HTTP 账号，失效或已耗尽账号不能掩盖真实额度失败
                    websocket_rejected |= (request
                        .attempt
                        .account_eligibility()
                        .bypasses_local_eligibility()
                        || account.status_projection(SystemTime::now(), None).status
                            == AccountStatus::Normal)
                        && !request.attempt.excluded_accounts().contains(account.id())
                        && !request.attempt.excludes_proxy(account.outbound_proxy());
                    rejected.insert(account.id().clone());
                }
            }
            if let Some((error, index)) = first_error {
                return Err((error.into(), Some(index)));
            }
        }
        if !rejected.is_empty() {
            accounts.retain(|account| !rejected.contains(account.id()));
        }
        Ok(websocket_rejected)
    }

    // 资格变化时先回到完整候选评估，避免占用即将放弃的租约
    async fn reload_for_lease(
        &self,
        attempt: &AttemptContext,
        selected: &AccountCandidate,
        probe: Option<&CreditProbe>,
        context: &mut AccountSelectionContext,
        projection_key: Option<&SchedulingProjectionKey>,
        snapshot_retries: &mut u32,
    ) -> Result<Option<(ProviderAccount, CodexRuntimeCredential)>, CredentialSelectionError> {
        let original = probe.map_or(&selected.account, |probe| &probe.account);
        let (account, runtime) = match self.repository.reload_selected_credential(original).await {
            Ok(reloaded) => reloaded,
            Err(CredentialRepositoryError::RevisionConflict(_)) => {
                if let Some(key) = projection_key {
                    self.scheduling_projection.invalidate(key);
                }
                retry_account_snapshot(attempt, Some(&selected.account), snapshot_retries)?;
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
        // 快照一致仍可能在插件选号或异步重读时跨过凭据到期或排班边界
        context.now = SystemTime::now();
        let eligibility = if probe.is_some() {
            &selected.account
        } else {
            &account
        };
        if !context.eligibility.bypasses_local_eligibility()
            && (eligibility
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
        let selection_hint = request
            .session_affinity_observation
            .is_some_and(CodexSessionAffinity::is_selection_hint);
        let cache_preference = request
            .session_affinity_observation
            .is_some_and(CodexSessionAffinity::is_cache_preference);
        // 固定账号时无需用缓存选号，也不应改写普通请求的缓存偏好
        let mut binding_key = request.session_affinity_key.filter(|_| {
            !diagnostic && (!cache_preference || request.attempt.required_account().is_none())
        });
        let policy = request.attempt.account_selection_policy();
        let affinity_mode = policy.account_affinity();
        // 缓存命中不能证明是旧会话，选号和取得租约后的复核须使用同一迁移规则
        let binding_policy = if cache_preference {
            policy.with_migrate_session_on_account_loss(true)
        } else {
            policy
        };
        let optional_cache_binding = selection_hint
            && affinity_mode == AccountAffinity::Preferred
            && binding_policy.migrate_session_on_account_loss();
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
        let constraints = AccountConstraints::resolve(request.attempt, &self.provider_kind, model)?;
        let pinned_account = constraints.pinned_account();
        let requirements = CandidateRequirements {
            scope: request.attempt.account_scope().map(Arc::as_ref),
            model,
            diagnostic,
            daybreak: request.daybreak,
            native_protocol: request.native_protocol,
            requires_websocket: request.requires_websocket,
        };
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
        // 单账号出队复核已覆盖完整范围，热绑定仍保留投影冲突后的完整重试
        let single_account = request
            .attempt
            .account_scope()
            .is_some_and(|scope| scope.account_count_upper_bound() <= 1);
        let projection_key = match (model, request.attempt.account_scope()) {
            (CodexSelectionModel::Requested(model), Some(scope))
                if !diagnostic
                    && pinned_account.is_none()
                    && binding_key.is_some()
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
                        requires_websocket: request.requires_websocket,
                        concurrency_pool,
                    }),
            _ => None,
        };
        let mut refresh_candidates = false;
        let mut unavailable_probes = BTreeSet::new();
        let mut queued_binding = None;
        let mut snapshot_retries = 0;
        'capacity: loop {
            let binding = if let Some(key) = binding_key {
                match self.lookup_session_affinity(key).await {
                    Ok(binding) => binding,
                    Err(error) if optional_cache_binding => {
                        tracing::warn!(%error, "OpenAI cache preference lookup unavailable");
                        binding_key = None;
                        None
                    }
                    Err(error) => return Err(error),
                }
            } else {
                None
            };
            let force_full = std::mem::take(&mut refresh_candidates);
            // 只有固定归属的等待者可缩小重查范围，可分流请求还需发现其他账号释放的容量
            let queued_account = waiting
                .queued_key()
                .filter(|&queued| {
                    !force_full
                        && !single_account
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
            let bound_account = binding.as_ref().map(ProviderSessionBinding::account_id);
            if session_migration_blocked(
                binding_policy,
                &self.provider_kind,
                bound_account,
                &accounts,
                self.repository.store().as_ref(),
            )
            .await
            .map_err(|source| CredentialSelectionError::Store(ErrorSource::new(source)))?
            {
                return Err(CredentialSelectionError::SessionMigrationBlocked);
            }
            constraints.validate_binding(binding.as_ref())?;
            let image_primary = binding
                .as_ref()
                .filter(|_| {
                    matches!(model, CodexSelectionModel::Image(_))
                        && affinity_mode == AccountAffinity::Strict
                        && pinned_account.is_none()
                })
                .map(ProviderSessionBinding::account_id)
                .filter(|id| accounts.iter().any(|account| account.id() == *id));
            let (accounts, model_access_rejected) =
                requirements.authorized_accounts(&self.provider_kind, accounts);
            let mut eligible = Vec::with_capacity(accounts.len());
            let catalog_snapshot = self
                .catalog
                .snapshot_after_cookies(&accounts)
                .await
                .ok()
                .flatten();
            let catalog_time = SystemTime::now();
            let mut catalog_rejected = 0_usize;
            let mut checks = Vec::new();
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
                let (required_protocol, check_ws) = match requirements.route(
                    &account,
                    adapter.as_deref(),
                    catalog_snapshot.as_deref(),
                    catalog_time,
                    pinned_account,
                ) {
                    CandidateRoute::Rejected => continue,
                    CandidateRoute::CatalogRejected => {
                        catalog_rejected += 1;
                        continue;
                    }
                    CandidateRoute::Adapter => {
                        eligible.push(account);
                        continue;
                    }
                    CandidateRoute::Native {
                        protocol,
                        check_websocket,
                    } => (protocol, check_websocket),
                };
                native_accounts.insert(account.id().clone());
                // OAuth 的原生协议固定，只有 API Key 需要读取与 revision 绑定的协议配置
                let check_protocol = required_protocol.is_some()
                    && account.authentication_kind() == CODEX_AUTHENTICATION_KIND_API_KEY;
                if check_protocol || check_ws {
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
                    checks.push(TransportCheck {
                        index: eligible.len(),
                        protocol: required_protocol,
                    });
                }
                eligible.push(account);
            }
            let websocket_rejected = match self
                .check_transports(request, &mut eligible, &checks, pinned_account.is_some())
                .await
            {
                Ok(rejected) => rejected,
                Err((CredentialRepositoryError::RevisionConflict(_), index)) => {
                    if let Some(key) = projection_key.as_ref() {
                        self.scheduling_projection.invalidate(key);
                    }
                    refresh_candidates = true;
                    // 整批故障不能推断冲突账号
                    let changed = index.map(|i| &eligible[i]);
                    retry_account_snapshot(request.attempt, changed, &mut snapshot_retries)?;
                    continue 'capacity;
                }
                Err((error, _)) => return Err(error.into()),
            };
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
            let client_key = request.attempt.client_api_key_ref();
            let use_assignment_cursor = policy.strategy() == RotationStrategy::RoundRobin
                && pinned_account.is_none()
                && !(binding.is_some()
                    && (follow_only || affinity_mode == AccountAffinity::Preferred))
                && queued_account.is_none();
            let (
                (rate_limits, model_rate_limited_accounts),
                scheduling,
                assignment_cursor,
                planned_resets,
            ) = futures::try_join!(
                async {
                    if diagnostic {
                        return Ok(Default::default());
                    }
                    Ok(self
                        .load_candidate_cooldowns(&accounts, &account_ids, &native_accounts, model)
                        .await)
                },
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
                            shift_usage: None,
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
            // 只在本次原生推理的候选中暂时移除套餐阻塞，凭据重读与反馈仍使用原始事实
            // 不把这次许可发布到共享投影，也不绕过排班、限额、冷却或并发准入
            let mut probes = HashMap::new();
            if request.managed_upstream && !diagnostic {
                for candidate in &mut candidates {
                    let account = &candidate.account;
                    if let Some(snapshot_at) = self.quota.credit_probe_snapshot(account)
                        && native_accounts.contains(account.id())
                        && !unavailable_probes.contains(account.id())
                    {
                        let projected = account.clone().with_account_facts(
                            account.enabled(),
                            account.credential_state(),
                            QuotaState::unknown(),
                            account.last_error_reason(),
                            account.last_error_message().map(str::to_owned),
                        );
                        probes.insert(
                            account.id().clone(),
                            CreditProbe {
                                account: std::mem::replace(&mut candidate.account, projected),
                                snapshot_at,
                            },
                        );
                    }
                }
            }
            if !planned_resets.is_empty() {
                for candidate in &mut candidates {
                    candidate.planned_weekly_reset =
                        planned_resets.get(candidate.account.id()).copied();
                }
            }
            let mut affinity =
                binding
                    .as_ref()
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
            let follow_account = bound_account.filter(|_| follow_only);
            let ownership = AccountScheduleOwnership {
                bound_account: bound_account.filter(|_| !selection_hint),
                follow_only,
                pinned_account,
            };
            let session_exclusions = cyber_policy_scope
                .as_ref()
                .and_then(|scope| scope.state.as_ref());
            let excluded = constraints.excluded_accounts(&candidates, session_exclusions);
            let mut shortest_retry = None;
            let mut busy_accounts = BTreeSet::new();
            let binding_wait_error = |rejection| {
                if rejection == QueueRejection::Timeout
                    && pinned_account.is_none()
                    && let Some(account) = follow_account
                {
                    // 只报告本轮授权范围内已确认的限制，普通并发等待沿用队列错误
                    let parent = candidates.iter().find(|c| c.account.id() == account);
                    let reason = match (parent, model.model(), request.attempt.account_scope()) {
                        (Some(parent), _, _) if parent.account.quota_paused() => {
                            "The parent session's account is paused by its quota limit."
                        }
                        (Some(_), _, _) => {
                            return CredentialSelectionError::QueueRejected(rejection);
                        }
                        (None, Some(model), Some(scope))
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
                    deferred_until: Default::default(),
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
                if candidates.len() == 1 || waiting.may_block() {
                    for candidate in &candidates {
                        if !waiting.can_try(candidate.account.id()) {
                            context.busy_accounts.insert(candidate.account.id().clone());
                        }
                    }
                }
                // 混合池优先用可用的付费账号发现完整目录，其余账号仍可发现视频工具
                if matches!(model, CodexSelectionModel::McpDiscovery)
                    && context.preferred_account.is_none()
                {
                    let mut paid = context.clone();
                    paid.excluded_accounts.extend(
                        candidates
                            .iter()
                            .filter(|c| {
                                !crate::credential::MediaAccess::PaidOAuth.allows(&c.account)
                            })
                            .map(|c| c.account.id().clone()),
                    );
                    context.preferred_account = AccountSelector
                        .select(&candidates, &paid)
                        .map(|choice| choice.candidate().account.id().clone());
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
                // 绑定和排队只查目标账号，普通选号成功时无需构建和排序全池等待列表
                let can_wait_for = |id: &ProviderAccountId| {
                    candidates.iter().any(|candidate| {
                        candidate.account.id() == id
                            && AccountSelector.can_wait_for(candidate, &context)
                    })
                };
                if let Some(queued) = queued_account.as_ref() {
                    if waiting.can_try(queued) && selection.is_some() {
                        // 目标已有空位，恢复完整容量观测后再尝试准入
                        refresh_candidates = true;
                    } else if follow_only || can_wait_for(queued) {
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
                        && can_wait_for(account)
                });
                let selection = affinity.apply_preference(
                    selection,
                    &candidates,
                    &context,
                    &excluded,
                    follow_account,
                )?;
                // 严格亲和可以等待容量和调度延迟，策略排除不能被当作繁忙账号恢复
                let selection = selection.filter(|selection| {
                    preferred_wait.is_none()
                        || selection.is_policy_choice()
                        || !matches!(
                            selection.preferred(),
                            PreferredAccountSelection::Blocked(
                                AccountSchedulingBlocker::ConcurrencyLimit
                                    | AccountSchedulingBlocker::PolicyDelay
                            )
                        )
                });
                request.attempt.trace().account_selection(
                    &candidates,
                    &context,
                    selection.as_ref(),
                );
                // 严格绑定只允许等待刚复核的目标，入队前无需重复展开，空位出现后仍全量复核
                let wait_for_owner = selection.is_none()
                    && !follow_only
                    && preferred_wait.is_some()
                    && preferred_wait == projected_account;
                if projection.is_some()
                    && !wait_for_owner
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
                        waiting.recheck_by(context.deferred_until.get(account).copied());
                        waiting
                            .wait(std::slice::from_ref(account))
                            .await
                            .map_err(binding_wait_error)?;
                        continue 'capacity;
                    }
                    let queue_enabled = !diagnostic && queue_policy.max_waiting > 0;
                    let wait_candidates = if queue_enabled {
                        AccountSelector.wait_targets(
                            &candidates,
                            &context,
                            &waiting,
                            preferred_wait,
                        )
                    } else {
                        Default::default()
                    };
                    if !wait_candidates.is_empty() {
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
                        &self.quota,
                        websocket_rejected,
                        session_exclusions,
                    ));
                };
                affinity.observe_preferred_selection(selection.preferred());
                let selected = selection.candidate();
                let probe = probes.get(selected.account.id());
                let capacity = AccountSelector.capacity_snapshot(&candidates, &context);
                let Some((account, runtime)) = self
                    .reload_for_lease(
                        request.attempt,
                        selected,
                        probe,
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
                request
                    .attempt
                    .verify_admission_revision()
                    .await
                    .map_err(|error| {
                        CredentialSelectionError::AdmissionUnavailable(
                            gateway_core::error::ErrorSource::new(error),
                        )
                    })?;
                let guard = match self
                    .leases
                    .try_acquire(ProviderLeaseRequest::Scheduling(
                        ProviderSchedulingLeaseRequest::new(
                            self.provider_kind.clone(),
                            account.id().clone(),
                            account.revision(),
                            context.concurrency_limit(selected),
                            context.rpm_limit(selected),
                            request.attempt.deadline(),
                        )
                        .with_queue_claim(waiting.claim(account.id()))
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
                waiting.acquired(account.id());
                if let Some(probe) = probe {
                    let claimed = self
                        .quota
                        .claim_credit_probe(&account, probe.snapshot_at)
                        .await;
                    if !matches!(claimed, Ok(true)) {
                        guard.release().await?;
                        claimed.map_err(|error| {
                            CredentialSelectionError::Store(ErrorSource::new(error))
                        })?;
                        if self
                            .quota
                            .credit_probe_snapshot(&account)
                            .is_some_and(|latest| latest != probe.snapshot_at)
                        {
                            retry_account_snapshot(
                                request.attempt,
                                Some(&account),
                                &mut snapshot_retries,
                            )?;
                        } else {
                            // 另一实例可能因准入冲突归还机会，领取失败只在本次选号内跳过
                            unavailable_probes.insert(account.id().clone());
                        }
                        refresh_candidates = true;
                        continue 'capacity;
                    }
                }
                let mut binding_account = image_primary_to_keep.unwrap_or(account.id());
                if affinity_mode == AccountAffinity::Preferred
                    && !binding_off_shift
                    && let Some(primary) = binding.as_ref()
                    && (primary.account_id() == account.id()
                        || pinned_account.is_some()
                        || !self
                            .preferred_primary_needs_migration(
                                primary,
                                requirements.scope,
                                queue_policy.timeout,
                                binding_policy,
                            )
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
                let admitted = match admission {
                    Some(admission) => {
                        self.admit_selected_account(
                            admission,
                            optional_cache_binding,
                            request.attempt,
                            queue_rejection,
                        )
                        .await
                    }
                    None => Ok(true),
                };
                if !matches!(admitted, Ok(true)) {
                    // 先领取才能阻止竞争失败的请求推进游标或绑定会话，准入失败时归还资格
                    let released = guard.release().await;
                    if probe.is_some() {
                        self.quota
                            .release_unadmitted_credit_probe(&account)
                            .await
                            .map_err(|error| {
                                CredentialSelectionError::Store(ErrorSource::new(error))
                            })?;
                        refresh_candidates = true;
                    }
                    released?;
                    admitted?;
                    if request.attempt.deadline().is_elapsed() {
                        return Err(CredentialSelectionError::AccountSnapshotChanged);
                    }
                    continue 'capacity;
                }
                if let Some(probe) = probe {
                    self.quota.retire_credit_probe(&account, probe.snapshot_at);
                }
                let affinity_telemetry = affinity.telemetry(account.id(), selection_hint);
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
                    account_switch = affinity_telemetry.account_relation == AccountRelation::Different,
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
                let (cookies, cloudflare) = self
                    .request_cookies(&account, request.request_url, runtime.cookies)
                    .await;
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
                    cloudflare,
                    cyber_policy_scope,
                    allows_account_state_mutation,
                    credit_probe: probe.is_some(),
                    affinity_telemetry,
                    admitted_session: binding_key.filter(|_| !selection_hint).cloned(),
                    capacity: capacity.map(AccountCapacitySnapshot::with_acquired_request),
                    guard,
                });
            }
        }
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

    /// 只按 Key 分组授权和账号整体状态迁移，临时分流仍允许恢复热缓存
    async fn preferred_primary_needs_migration(
        &self,
        binding: &ProviderSessionBinding,
        scope: Option<&FrozenAccountScope>,
        recovery_window: Duration,
        policy: AccountSelectionPolicy,
    ) -> Result<bool, CredentialSelectionError> {
        if policy.migrate_session_on_account_loss()
            && scope.is_some_and(|scope| scope.excluded_by_client_groups(binding.account_id()))
        {
            return Ok(true);
        }
        let Some(account) = self
            .repository
            .store()
            .get_account(binding.account_id())
            .await
            .map_err(|source| CredentialSelectionError::Store(ErrorSource::new(source)))?
            .filter(|account| account.can_retain_session(&self.provider_kind))
        else {
            // 等待租约期间原账号可能刚被禁用，不能按初次选号的状态迁移
            return if policy.migrate_session_on_account_loss() {
                Ok(true)
            } else {
                Err(CredentialSelectionError::SessionMigrationBlocked)
            };
        };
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
}

fn binding_store_error(
    source: impl std::error::Error + Send + Sync + 'static,
) -> CredentialSelectionError {
    CredentialSelectionError::SessionBound(Box::new(CredentialSelectionError::Store(
        ErrorSource::new(source),
    )))
}

pub struct CodexCredentialLease {
    catalog: Option<Arc<CatalogContent>>,
    transport: ResponsesTransport,
    account: ProviderAccount,
    authentication: CodexRuntimeAuthentication,
    cookies: Vec<RuntimeCodexCookie>,
    cloudflare: Option<super::CloudflareCookieSnapshot>,
    installation_id: String,
    cyber_policy_scope: Option<CodexCyberPolicyScope>,
    allows_account_state_mutation: bool,
    credit_probe: bool,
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

    pub(crate) const fn transport(&self) -> ResponsesTransport {
        self.transport
    }

    #[must_use]
    pub const fn account(&self) -> &ProviderAccount {
        &self.account
    }

    pub(crate) fn credit_probe_quota(&self) -> Option<QuotaState> {
        self.credit_probe.then_some(self.account.quota())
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
    pub fn cloudflare_cookies(&self) -> Option<&super::CloudflareCookieSnapshot> {
        self.cloudflare.as_ref()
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
        matches!(self.account_relation(), AccountRelation::Different)
    }

    #[must_use]
    pub(crate) const fn account_relation(&self) -> AccountRelation {
        self.affinity_telemetry.account_relation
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
    quota: &super::CodexCredentialQuotaService,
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
    if shortest_retry.is_some()
        || candidates
            .iter()
            .any(|candidate| AccountSelector.can_wait_for(candidate, context))
    {
        return CredentialSelectionError::CapacityUnavailable {
            retry_after: shortest_retry,
        };
    }
    // 空池和策略排除不能判成额度耗尽
    let mut statuses = remaining.clone().map(|candidate| {
        candidate
            .account
            .status_projection(context.now, candidate.signals.cooldown)
            .status
    });
    let quota_exhausted = !context.eligibility.bypasses_local_eligibility()
        && statuses.next() == Some(AccountStatus::QuotaExhausted)
        && statuses.all(|status| status == AccountStatus::QuotaExhausted);
    if quota_exhausted && !websocket_rejected {
        let reset_at = remaining
            .filter(|candidate| context.allows_shift(candidate))
            .filter(|candidate| {
                context
                    .account_scope
                    .as_ref()
                    .is_none_or(|scope| scope.allows(candidate.account.id()))
            })
            .filter_map(|candidate| quota.exhausted_reset_at(&candidate.account))
            .filter(|at| *at > context.now)
            .min();
        CredentialSelectionError::QuotaExhausted { reset_at }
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
    account: Option<&ProviderAccount>,
    retries: &mut u32,
) -> Result<(), CredentialSelectionError> {
    let retry = *retries < MAX_ACCOUNT_SNAPSHOT_RETRIES;
    if retry {
        *retries += 1;
    }
    attempt.trace().record(
        "account.snapshot_conflict",
        serde_json::json!({
            "accountId": account.map(|a| a.id().as_str()),
            "credentialRevision": account.map(|a| a.revision().get()),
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

fn minimum_duration(current: Option<Duration>, candidate: Option<Duration>) -> Option<Duration> {
    match (current, candidate) {
        (Some(current), Some(candidate)) => Some(current.min(candidate)),
        (Some(current), None) => Some(current),
        (None, candidate) => candidate,
    }
}
