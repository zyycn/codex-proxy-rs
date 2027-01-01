//! 请求级插件路由与账号调度计划；Core 保留目标、资格和租约复核

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fmt,
    num::NonZeroU32,
    sync::{Arc, Mutex, RwLock, Weak},
    time::{Duration, Instant, SystemTime},
};

use futures::future::BoxFuture;

use crate::{
    account::{
        AccountCandidate, AccountSelection, AccountSelectionContext, AccountSelector,
        ProviderAccountId,
    },
    concurrency::wait_now,
    engine::{extensions::ExtensionCallScope, nested::ExecutionEffects},
    identity::ProviderKind,
    operation::Operation,
    policy::ClientApiKeyId,
    routing::extensions::{ExtensionSetId, ExtensionSetReference},
    routing::{AccountGroupId, PublicModelId},
};

/// 模型路由插件的一次输入；正文仍保存在 `operation` 中，由 Runtime 按权限投影
#[derive(Clone)]
pub struct ModelRouteInput {
    request_id: super::ModelRequestId,
    client_key_id: ClientApiKeyId,
    account_group_ids: Arc<[AccountGroupId]>,
    extension_scope: ExtensionCallScope,
    operation: Operation,
    requested_model: PublicModelId,
    available_providers: BTreeSet<ProviderKind>,
    execution_effects: Arc<ExecutionEffects>,
    request_body_limit: Option<usize>,
}

impl ModelRouteInput {
    #[must_use]
    pub fn scope(&self) -> RequestPolicyScope<'_> {
        RequestPolicyScope {
            client_key_id: &self.client_key_id,
            account_group_ids: &self.account_group_ids,
            extensions: &self.extension_scope,
            provider: None,
            model: Some(self.requested_model.as_str()),
        }
    }

    #[must_use]
    pub const fn request_body_limit(&self) -> Option<usize> {
        self.request_body_limit
    }

    #[must_use]
    pub const fn request_id(&self) -> &super::ModelRequestId {
        &self.request_id
    }

    #[must_use]
    pub const fn operation(&self) -> &Operation {
        &self.operation
    }

    #[must_use]
    pub const fn requested_model(&self) -> &PublicModelId {
        &self.requested_model
    }

    #[must_use]
    pub const fn available_providers(&self) -> &BTreeSet<ProviderKind> {
        &self.available_providers
    }

    /// 只供受信 Runtime 记录本次策略调用已经产生的外部副作用，不进入插件 wire
    #[must_use]
    pub fn execution_effects(&self) -> Arc<ExecutionEffects> {
        Arc::clone(&self.execution_effects)
    }
}

impl fmt::Debug for ModelRouteInput {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ModelRouteInput")
            .field("request_id", &self.request_id)
            .field("client_key_id", &self.client_key_id)
            .field("account_group_ids", &self.account_group_ids)
            .field("operation", &self.operation.kind())
            .field("requested_model", &self.requested_model)
            .field("available_providers", &self.available_providers)
            .finish()
    }
}

/// 模型路由结果；Runtime 区分未处理、明确拒绝和调用故障
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelRouteDecision {
    Unhandled,
    Route {
        provider: Option<ProviderKind>,
        model: Option<PublicModelId>,
    },
    Reject,
}

/// Provider 在本轮选号中已解析的归属，用于投影候选关系与复核插件决定
#[derive(Debug, Default, Clone, Copy)]
pub struct AccountScheduleOwnership<'a> {
    pub bound_account: Option<&'a ProviderAccountId>,
    pub follow_only: bool,
    pub pinned_account: Option<&'a ProviderAccountId>,
}

/// 本轮内置选号如何对待这个候选；显式选号仍受宿主资格和固定归属约束
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountScheduleRole {
    Ordinary,
    Preferred,
    FollowOnly,
    Pinned,
}

/// 账号调度插件可见的单个候选事实，不包含凭据或账号资料
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountScheduleCandidate {
    account_id: ProviderAccountId,
    session_bound: bool,
    role: AccountScheduleRole,
    available: bool,
    weight: u16,
    in_flight: u32,
    maximum_concurrency: u32,
    last_started_at: Option<SystemTime>,
    quota_reset_at: Option<SystemTime>,
    quota_remaining_rank: Option<u64>,
    failure_rate_basis_points: Option<u16>,
    first_output_latency_ms: Option<u64>,
}

impl AccountScheduleCandidate {
    #[must_use]
    pub const fn session_bound(&self) -> bool {
        self.session_bound
    }

    #[must_use]
    pub const fn role(&self) -> AccountScheduleRole {
        self.role
    }

    #[must_use]
    pub const fn available(&self) -> bool {
        self.available
    }

    #[must_use]
    pub const fn account_id(&self) -> &ProviderAccountId {
        &self.account_id
    }

    #[must_use]
    pub const fn weight(&self) -> u16 {
        self.weight
    }

    #[must_use]
    pub const fn in_flight(&self) -> u32 {
        self.in_flight
    }

    #[must_use]
    pub const fn maximum_concurrency(&self) -> u32 {
        self.maximum_concurrency
    }

    #[must_use]
    pub const fn last_started_at(&self) -> Option<SystemTime> {
        self.last_started_at
    }

    #[must_use]
    pub const fn quota_reset_at(&self) -> Option<SystemTime> {
        self.quota_reset_at
    }

    #[must_use]
    pub const fn quota_remaining_rank(&self) -> Option<u64> {
        self.quota_remaining_rank
    }

    #[must_use]
    pub const fn failure_rate_basis_points(&self) -> Option<u16> {
        self.failure_rate_basis_points
    }

    #[must_use]
    pub const fn first_output_latency_ms(&self) -> Option<u64> {
        self.first_output_latency_ms
    }
}

/// 账号调度输入；Key 与账号组仅用于 Runtime 匹配绑定，不发送给插件
#[derive(Debug, Clone)]
pub struct AccountScheduleInput {
    request_id: super::ModelRequestId,
    attempt_index: NonZeroU32,
    client_key_id: ClientApiKeyId,
    account_group_ids: Arc<[AccountGroupId]>,
    extension_scope: ExtensionCallScope,
    provider: ProviderKind,
    model: Option<String>,
    candidates: Vec<AccountScheduleCandidate>,
    execution_effects: Arc<ExecutionEffects>,
    request_body_limit: Option<usize>,
}

impl AccountScheduleInput {
    #[must_use]
    pub fn scope(&self) -> RequestPolicyScope<'_> {
        RequestPolicyScope {
            client_key_id: &self.client_key_id,
            account_group_ids: &self.account_group_ids,
            extensions: &self.extension_scope,
            provider: Some(&self.provider),
            model: self.model.as_deref(),
        }
    }

    #[must_use]
    pub const fn request_body_limit(&self) -> Option<usize> {
        self.request_body_limit
    }

    #[must_use]
    pub const fn request_id(&self) -> &super::ModelRequestId {
        &self.request_id
    }

    #[must_use]
    pub const fn attempt_index(&self) -> NonZeroU32 {
        self.attempt_index
    }

    #[must_use]
    pub const fn provider(&self) -> &ProviderKind {
        &self.provider
    }

    #[must_use]
    pub fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    #[must_use]
    pub fn candidates(&self) -> &[AccountScheduleCandidate] {
        &self.candidates
    }

    /// 只供受信 Runtime 记录本次策略调用已经产生的外部副作用，不进入插件 wire
    #[must_use]
    pub fn execution_effects(&self) -> Arc<ExecutionEffects> {
        Arc::clone(&self.execution_effects)
    }
}

/// 同一轮委托中的每个候选账号最多一条规则
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountScheduleRule {
    Exclude {
        account_id: ProviderAccountId,
    },
    Delay {
        account_id: ProviderAccountId,
        delay_ms: NonZeroU32,
    },
    Score {
        account_id: ProviderAccountId,
        score: u8,
    },
}

/// 账号调度结果，插件选中的账号仍须通过 Core 资格复核并取得 Provider 租约
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountScheduleDecision {
    Pick(ProviderAccountId),
    Delegate { rules: Vec<AccountScheduleRule> },
    Reject,
}

type DelayScope = (NonZeroU32, ProviderKind);
type AccountDeadlines = BTreeMap<ProviderAccountId, Instant>;

/// 同一请求的多轮选号共享截止时刻，包括队满或超时后的立即重选
#[derive(Default)]
struct ScheduleDelays {
    by_scope: Mutex<BTreeMap<DelayScope, AccountDeadlines>>,
}

impl ScheduleDelays {
    fn project(
        &self,
        scope: &DelayScope,
        eligible: &[&AccountCandidate],
        context: &mut AccountSelectionContext,
    ) {
        context.deferred_until.clear();
        let mut scopes = self
            .by_scope
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(deadlines) = scopes.get_mut(scope) else {
            return;
        };
        let now = wait_now();
        deadlines.retain(|_, until| *until > now);
        if deadlines.is_empty() {
            scopes.remove(scope);
            return;
        }
        for candidate in eligible {
            let id = candidate.account.id();
            if let Some(&until) = deadlines.get(id) {
                context.deferred_until.insert(id.clone(), until);
            }
        }
    }

    fn record(
        &self,
        scope: DelayScope,
        delays: Vec<(ProviderAccountId, NonZeroU32)>,
        context: &mut AccountSelectionContext,
    ) {
        if delays.is_empty() {
            return;
        }
        let mut scopes = self
            .by_scope
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let deadlines = scopes.entry(scope).or_default();
        let now = wait_now();
        for (id, ms) in delays {
            let until = now + Duration::from_millis(ms.get().into());
            deadlines.insert(id.clone(), until);
            context.deferred_until.insert(id, until);
        }
    }
}

/// 重试策略只能收窄宿主决定；不能自行创造恢复路径
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryDecision {
    Delegate,
    Stop,
    Retry,
}

/// 协调器计算的安全失败事实；无凭据、原始错误或请求正文
#[derive(Debug, Clone)]
pub struct RetryFacts {
    pub attempt_index: NonZeroU32,
    pub provider: ProviderKind,
    pub model: Option<String>,
    pub error_kind: crate::error::ProviderErrorKind,
    pub upstream_status: Option<u16>,
    pub send_state: super::UpstreamSendState,
    pub remaining_routing_attempts: u32,
    pub remaining_deadline: std::time::Duration,
    pub retry_allowed: bool,
}

#[derive(Debug, Clone)]
pub struct RetryInput {
    pub request_id: super::ModelRequestId,
    client_key_id: ClientApiKeyId,
    account_group_ids: Arc<[AccountGroupId]>,
    extension_scope: ExtensionCallScope,
    pub facts: RetryFacts,
    execution_effects: Arc<ExecutionEffects>,
    request_body_limit: Option<usize>,
}

impl RetryInput {
    #[must_use]
    pub fn scope(&self) -> RequestPolicyScope<'_> {
        RequestPolicyScope {
            client_key_id: &self.client_key_id,
            account_group_ids: &self.account_group_ids,
            extensions: &self.extension_scope,
            provider: Some(&self.facts.provider),
            model: self.facts.model.as_deref(),
        }
    }

    #[must_use]
    pub const fn request_body_limit(&self) -> Option<usize> {
        self.request_body_limit
    }

    #[must_use]
    pub fn execution_effects(&self) -> Arc<ExecutionEffects> {
        Arc::clone(&self.execution_effects)
    }
}

/// 策略调用失败不携带插件原始消息，避免跨层泄漏不可信诊断
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("request policy call failed")]
pub struct RequestPolicyFault;

/// Provider 选择器需要区分明确拒绝、策略故障和等待期间过期的选择
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum AccountPolicyError {
    #[error("account scheduling policy left no selectable account")]
    Filtered,
    #[error("account scheduling policy rejected the request")]
    Rejected,
    #[error("account scheduling policy failed")]
    Fault,
    #[error("account scheduling candidate became stale")]
    StaleCandidate,
}

/// 在投影正文和候选前已知的绑定事实，Provider 在路由阶段尚未确定
#[derive(Clone, Copy)]
pub struct RequestPolicyScope<'a> {
    pub client_key_id: &'a ClientApiKeyId,
    pub account_group_ids: &'a [AccountGroupId],
    pub extensions: &'a ExtensionCallScope,
    pub provider: Option<&'a ProviderKind>,
    pub model: Option<&'a str>,
}

#[derive(Clone, Copy)]
pub enum RequestPolicyStage {
    Routing,
    Scheduling,
    Retry,
}

/// 一个发布代次的不可变请求策略计划
pub trait RequestPolicyPlan: Send + Sync + fmt::Debug {
    /// 无绑定范围的策略接收全部输入，按范围编译的计划可提前跳过未命中的阶段
    fn matches(&self, _stage: RequestPolicyStage, _scope: RequestPolicyScope<'_>) -> bool {
        true
    }

    fn retry_decision(
        &self,
        _input: RetryInput,
    ) -> BoxFuture<'static, Result<RetryDecision, RequestPolicyFault>> {
        Box::pin(async { Ok(RetryDecision::Delegate) })
    }

    fn route_model(
        &self,
        input: ModelRouteInput,
    ) -> BoxFuture<'static, Result<ModelRouteDecision, RequestPolicyFault>>;

    fn schedule_account(
        &self,
        input: AccountScheduleInput,
    ) -> BoxFuture<'static, Result<AccountScheduleDecision, RequestPolicyFault>>;
}

/// 同一次请求冻结的策略计划和授权身份；完整集合引用保活所有 RPC 会话
#[derive(Clone)]
pub struct RequestPolicyContext {
    plan: Arc<dyn RequestPolicyPlan>,
    schedule_delays: Arc<ScheduleDelays>,
    _generation: ExtensionSetReference,
    request_id: super::ModelRequestId,
    client_key_id: ClientApiKeyId,
    account_group_ids: Arc<[AccountGroupId]>,
    extension_scope: ExtensionCallScope,
    execution_effects: Arc<ExecutionEffects>,
    request_body_limit: Option<usize>,
}

impl fmt::Debug for RequestPolicyContext {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RequestPolicyContext")
            .field("request_id", &self.request_id)
            .field("client_key_id", &self.client_key_id)
            .field("account_group_ids", &self.account_group_ids)
            .finish_non_exhaustive()
    }
}

impl RequestPolicyContext {
    fn matches(
        &self,
        stage: RequestPolicyStage,
        extensions: &ExtensionCallScope,
        provider: Option<&ProviderKind>,
        model: Option<&str>,
    ) -> bool {
        self.plan.matches(
            stage,
            RequestPolicyScope {
                client_key_id: &self.client_key_id,
                account_group_ids: &self.account_group_ids,
                extensions,
                provider,
                model,
            },
        )
    }

    pub(super) fn routes_model(&self, model: &PublicModelId) -> bool {
        self.matches(
            RequestPolicyStage::Routing,
            &self.extension_scope,
            None,
            Some(model.as_str()),
        )
    }

    /// 路由、调度和重试沿用同一次模型执行的冻结预算
    #[must_use]
    pub const fn with_request_body_limit(mut self, bytes: usize) -> Self {
        self.request_body_limit = Some(bytes);
        self
    }

    /// 只有未命中或明确委托才沿用宿主决定
    ///
    /// # Errors
    ///
    /// 调用失败或策略要求宿主未允许的重试时返回策略故障
    pub async fn retry_decision(
        &self,
        facts: RetryFacts,
    ) -> Result<RetryDecision, RequestPolicyFault> {
        let extension_scope = self
            .extension_scope
            .clone()
            .for_attempt(facts.attempt_index);
        if !self.matches(
            RequestPolicyStage::Retry,
            &extension_scope,
            Some(&facts.provider),
            facts.model.as_deref(),
        ) {
            return Ok(RetryDecision::Delegate);
        }
        let retry_allowed = facts.retry_allowed;
        let decision = self
            .plan
            .retry_decision(RetryInput {
                request_id: self.request_id.clone(),
                client_key_id: self.client_key_id.clone(),
                account_group_ids: self.account_group_ids.clone(),
                extension_scope,
                facts,
                execution_effects: Arc::clone(&self.execution_effects),
                request_body_limit: self.request_body_limit,
            })
            .await?;
        if decision == RetryDecision::Retry && !retry_allowed {
            return Err(RequestPolicyFault);
        }
        Ok(decision)
    }

    #[must_use]
    pub fn new(
        plan: Arc<dyn RequestPolicyPlan>,
        generation: ExtensionSetReference,
        request_id: super::ModelRequestId,
        client_key_id: ClientApiKeyId,
        mut account_group_ids: Vec<AccountGroupId>,
    ) -> Self {
        account_group_ids.sort();
        account_group_ids.dedup();
        Self {
            plan,
            schedule_delays: Arc::default(),
            _generation: generation,
            request_id,
            client_key_id,
            account_group_ids: account_group_ids.into(),
            extension_scope: ExtensionCallScope::default(),
            execution_effects: Arc::new(ExecutionEffects::default()),
            request_body_limit: None,
        }
    }

    /// 附着父子调用图；计划必须跳过集合中的实例，防止直接或间接重入
    #[must_use]
    pub fn with_extension_scope(mut self, extension_scope: ExtensionCallScope) -> Self {
        self.extension_scope = extension_scope;
        self
    }

    #[must_use]
    pub(crate) fn with_execution_effects(mut self, effects: Arc<ExecutionEffects>) -> Self {
        self.execution_effects = effects;
        self
    }

    #[must_use]
    pub fn extension_scope(&self) -> &ExtensionCallScope {
        &self.extension_scope
    }

    pub async fn route_model(
        &self,
        operation: Operation,
        requested_model: PublicModelId,
        available_providers: BTreeSet<ProviderKind>,
    ) -> Result<ModelRouteDecision, RequestPolicyFault> {
        self.plan
            .route_model(ModelRouteInput {
                request_id: self.request_id.clone(),
                client_key_id: self.client_key_id.clone(),
                account_group_ids: Arc::clone(&self.account_group_ids),
                extension_scope: self.extension_scope.clone(),
                operation,
                requested_model,
                available_providers,
                execution_effects: Arc::clone(&self.execution_effects),
                request_body_limit: self.request_body_limit,
            })
            .await
    }

    /// 插件只处理宿主候选；返回后的上下文保留过滤结果，供亲和重选和等待共用
    pub async fn select_account<'a>(
        &self,
        attempt_index: NonZeroU32,
        provider: &ProviderKind,
        model: Option<&str>,
        candidates: &'a [AccountCandidate],
        context: &mut AccountSelectionContext,
        ownership: AccountScheduleOwnership<'_>,
    ) -> Result<Option<AccountSelection<'a>>, AccountPolicyError> {
        let extension_scope = self.extension_scope.clone().for_attempt(attempt_index);
        if !self.matches(
            RequestPolicyStage::Scheduling,
            &extension_scope,
            Some(provider),
            model,
        ) {
            return Ok(AccountSelector.select(candidates, context));
        }
        let eligible = AccountSelector.policy_candidates(candidates, context);
        if eligible.is_empty() {
            return Ok(None);
        }
        let scope = (attempt_index, provider.clone());
        self.schedule_delays.project(&scope, &eligible, context);
        // 原生队列仍按周期重查资格，所有候选都在延迟中时无需重复调用插件
        if context.deferred_until.len() == eligible.len() {
            return Ok(None);
        }
        let projected = eligible
            .iter()
            .map(|candidate| {
                let id = Some(candidate.account.id());
                let session_bound = ownership.bound_account == id;
                AccountScheduleCandidate {
                    session_bound,
                    role: if ownership.pinned_account == id {
                        AccountScheduleRole::Pinned
                    } else if session_bound && ownership.follow_only {
                        AccountScheduleRole::FollowOnly
                    } else if context.preferred_account.as_ref() == id {
                        AccountScheduleRole::Preferred
                    } else {
                        AccountScheduleRole::Ordinary
                    },
                    account_id: candidate.account.id().clone(),
                    available: AccountSelector
                        .scheduling_blocker(candidate, context)
                        .is_none(),
                    weight: candidate.account.weight().get(),
                    in_flight: candidate.signals.in_flight,
                    maximum_concurrency: context.concurrency_limit(candidate).get(),
                    last_started_at: candidate.signals.last_started_at,
                    quota_reset_at: candidate.signals.quota_reset_at,
                    quota_remaining_rank: candidate.signals.quota_remaining_rank,
                    failure_rate_basis_points: candidate.signals.failure_rate_basis_points,
                    first_output_latency_ms: candidate.signals.first_output_latency_ms,
                }
            })
            .collect();
        let decision = self
            .plan
            .schedule_account(AccountScheduleInput {
                request_id: self.request_id.clone(),
                attempt_index,
                client_key_id: self.client_key_id.clone(),
                account_group_ids: Arc::clone(&self.account_group_ids),
                extension_scope,
                provider: provider.clone(),
                model: model.map(str::to_owned),
                candidates: projected,
                execution_effects: Arc::clone(&self.execution_effects),
                request_body_limit: self.request_body_limit,
            })
            .await
            .map_err(|_| AccountPolicyError::Fault)?;
        // 插件调用可能消耗显著时间；无论插件选择还是委托，均用返回时刻重新执行
        // 同一资格判断，不能让调用前尚未过期的候选在调用后被内置策略选中
        let constraints = match decision {
            AccountScheduleDecision::Reject => return Err(AccountPolicyError::Rejected),
            AccountScheduleDecision::Delegate { rules } => {
                validate_rules(rules, &eligible, ownership)?
            }
            AccountScheduleDecision::Pick(account_id) => {
                if ownership.pinned_account.is_some_and(|id| id != &account_id)
                    || AccountSelector
                        .select_policy_candidate(candidates, context, &account_id)
                        .is_none()
                {
                    return Err(AccountPolicyError::Fault);
                }
                context.now = SystemTime::now();
                return AccountSelector
                    .select_policy_candidate(candidates, context, &account_id)
                    .map(Some)
                    .ok_or(AccountPolicyError::StaleCandidate);
            }
        };
        context.excluded_accounts.extend(constraints.excluded);
        self.schedule_delays
            .record(scope, constraints.delays, context);
        context.now = SystemTime::now();
        // 调用插件期间可能已有延迟到期，显式 Pick 仍须符合调用时的可用标记
        if !context.deferred_until.is_empty() {
            let now = wait_now();
            context.deferred_until.retain(|_, until| *until > now);
        }
        if AccountSelector
            .policy_candidates(candidates, context)
            .is_empty()
        {
            return Err(AccountPolicyError::StaleCandidate);
        }
        Ok(AccountSelector.select_with_scores(candidates, context, &constraints.scores))
    }
}

#[derive(Default)]
struct ScheduleConstraints {
    excluded: Vec<ProviderAccountId>,
    delays: Vec<(ProviderAccountId, NonZeroU32)>,
    scores: BTreeMap<ProviderAccountId, u8>,
}

fn validate_rules(
    rules: Vec<AccountScheduleRule>,
    eligible: &[&AccountCandidate],
    ownership: AccountScheduleOwnership<'_>,
) -> Result<ScheduleConstraints, AccountPolicyError> {
    let mut constraints = ScheduleConstraints::default();
    if rules.is_empty() {
        return Ok(constraints);
    }
    // 从投影移除已处理的 ID，同时识别越界和重复，整组通过后才能改变选号或等待状态
    let mut remaining = eligible
        .iter()
        .map(|candidate| candidate.account.id())
        .collect::<HashSet<_>>();
    for rule in rules {
        let id = match &rule {
            AccountScheduleRule::Exclude { account_id }
            | AccountScheduleRule::Delay { account_id, .. }
            | AccountScheduleRule::Score { account_id, .. } => account_id,
        };
        if !remaining.remove(id) {
            return Err(AccountPolicyError::Fault);
        }
        match rule {
            AccountScheduleRule::Exclude { account_id } => constraints.excluded.push(account_id),
            AccountScheduleRule::Delay {
                account_id,
                delay_ms,
            } => constraints.delays.push((account_id, delay_ms)),
            AccountScheduleRule::Score { account_id, score } => {
                if score > 100 {
                    return Err(AccountPolicyError::Fault);
                }
                constraints.scores.insert(account_id, score);
            }
        }
    }
    let required = ownership
        .pinned_account
        .or(ownership.bound_account.filter(|_| ownership.follow_only));
    if constraints.excluded.len() == eligible.len()
        || required.is_some_and(|id| constraints.excluded.contains(id))
    {
        return Err(AccountPolicyError::Filtered);
    }
    Ok(constraints)
}

/// 策略计划注册冲突；同一代次不能被静默替换
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("request policy generation is already registered")]
pub struct RequestPolicyRegistrationError;

/// 按发布集合解析策略计划的非拥有索引
#[derive(Clone, Default)]
pub struct RequestPolicyExtensionIndex {
    sets: Arc<RwLock<BTreeMap<ExtensionSetId, Weak<dyn RequestPolicyPlan>>>>,
}

impl RequestPolicyExtensionIndex {
    pub fn register(
        &self,
        id: ExtensionSetId,
        plan: Arc<dyn RequestPolicyPlan>,
    ) -> Result<Arc<dyn RequestPolicyPlan>, RequestPolicyRegistrationError> {
        let mut sets = self
            .sets
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        sets.retain(|_, plan| plan.strong_count() > 0);
        if sets.contains_key(&id) {
            return Err(RequestPolicyRegistrationError);
        }
        sets.insert(id, Arc::downgrade(&plan));
        Ok(plan)
    }

    #[must_use]
    pub fn resolve(
        &self,
        generation: &ExtensionSetReference,
    ) -> Option<Arc<dyn RequestPolicyPlan>> {
        self.sets
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(generation.id())
            .and_then(Weak::upgrade)
    }
}
