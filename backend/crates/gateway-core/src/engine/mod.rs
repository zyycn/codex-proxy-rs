//! 模型请求生命周期、单行持久化 port 与 commit/send/cancellation 边界

mod account_protection;
pub mod admission;
pub mod authentication;
pub mod budget;
pub mod client_retry;
pub mod connection;
pub mod continuation;
pub mod coordinator;
pub mod execution;
pub mod extensions;
mod group_permissions;
pub mod middleware;
pub mod nested;
pub mod observation;
pub mod policy;
pub mod probe;
mod prompt_rewrite;
pub mod provider;
mod recent_request_persistence;
pub mod response_control;
mod retry;
pub mod session_protection;
pub mod upstream_adapter;

use crate::lifecycle::{Deadline, LeaseGuard};

pub use coordinator::{AttemptCoordinator, ResponseExecutionSession};
pub use recent_request_persistence::RecentRequestPersistence;

use std::collections::BTreeSet;
use std::fmt;
use std::net::IpAddr;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use thiserror::Error;

use crate::account::{
    AccountCandidate, AccountEligibilityPolicy, AccountRelation, AccountSelection,
    AccountSelectionContext, AccountSelectionPolicy, FastMode, ProviderAccountId,
};
use crate::engine::continuation::{ContinuationBinding, NativeContinuationPin};
use crate::error::{
    self, GatewayError, ProviderConnectionObservation, ProviderError, ProviderErrorKind, StoreError,
};
use crate::event::ProviderEvent;
use crate::identity::ProviderKind;
use crate::lifecycle::CancellationToken;
use crate::metering::{CostEstimate, Usage};
use crate::operation::OperationKind;
use crate::operation::ProviderSessionState;
use crate::policy::ClientApiKeyId;
use crate::routing::{ConfigRevision, PublicModelId, UpstreamModelId};
use crate::settings::OverloadWaitAction;
use crate::upstream::UpstreamSendState;
use crate::validation::{IdentifierError, validate_text};

/// `model_requests.id`
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ModelRequestId(String);

impl ModelRequestId {
    pub fn new(value: impl Into<String>) -> Result<Self, IdentifierError> {
        let value = value.into();
        validate_text(&value, 128, false, Some("req_"))?;
        Ok(Self(value))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ModelRequestId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// `model_requests.outcome`
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExecutionOutcome {
    Running,
    Succeeded,
    Failed,
    Cancelled,
    Incomplete,
}

impl ExecutionOutcome {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Incomplete => "incomplete",
        }
    }
}

/// Request-local attempt 的原因，不对应数据库表
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AttemptTrigger {
    Initial,
    AccountRetry,
}

pub use crate::upstream::AttemptTransport;

impl AttemptTrigger {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Initial => "initial",
            Self::AccountRetry => "account_retry",
        }
    }
}

/// 单次 attempt 的账号选择与账号绑定状态事实
///
/// `required_account` 用于管理端 connection test，或请求局部的同账号恢复 attempt；
/// 一旦设置，Provider 在本 attempt 内不得换号或切换 target
#[derive(Debug, Clone, Default)]
pub struct AccountAttemptContext {
    excluded_proxy_endpoints: Vec<crate::upstream::ProxyEndpoint>,
    excluded_accounts: BTreeSet<ProviderAccountId>,
    required_account: Option<ProviderAccountId>,
    state_owner: Option<ProviderAccountStateOwner>,
    credential_recovery_attempted: bool,
    eligibility: AccountEligibilityPolicy,
    account_scope: Option<Arc<crate::account::scope::FrozenAccountScope>>,
}

impl AccountAttemptContext {
    #[must_use]
    pub const fn new(
        excluded_accounts: BTreeSet<ProviderAccountId>,
        required_account: Option<ProviderAccountId>,
        state_owner: Option<ProviderAccountStateOwner>,
    ) -> Self {
        Self {
            excluded_proxy_endpoints: Vec::new(),
            excluded_accounts,
            required_account,
            state_owner,
            credential_recovery_attempted: false,
            eligibility: AccountEligibilityPolicy::Enforce,
            account_scope: None,
        }
    }

    /// 为管理端对固定账号的上游诊断创建上下文
    ///
    /// 诊断只绕过本地的被动可用性投影，不能换号，并继续受账号租约保护
    #[must_use]
    pub fn diagnostic(
        excluded_accounts: BTreeSet<ProviderAccountId>,
        target: probe::AccountProbeTarget,
        state_owner: Option<ProviderAccountStateOwner>,
    ) -> Self {
        let (required_account, eligibility) = target.into_selection();
        Self {
            excluded_proxy_endpoints: Vec::new(),
            excluded_accounts,
            required_account: Some(required_account),
            state_owner,
            credential_recovery_attempted: false,
            eligibility,
            account_scope: None,
        }
    }

    /// 附着本次尝试的冻结账号范围，包含路由候选的能力限制
    #[must_use]
    pub fn with_account_scope(
        mut self,
        scope: Arc<crate::account::scope::FrozenAccountScope>,
    ) -> Self {
        self.account_scope = Some(scope);
        self
    }

    /// 标记本请求已对即将选择的固定账号执行过一次凭据恢复
    #[must_use]
    pub const fn with_credential_recovery_attempted(mut self, attempted: bool) -> Self {
        self.credential_recovery_attempted = attempted;
        self
    }

    #[must_use]
    pub const fn excluded_accounts(&self) -> &BTreeSet<ProviderAccountId> {
        &self.excluded_accounts
    }

    #[must_use]
    pub const fn required_account(&self) -> Option<&ProviderAccountId> {
        self.required_account.as_ref()
    }

    #[must_use]
    pub const fn state_owner(&self) -> Option<&ProviderAccountStateOwner> {
        self.state_owner.as_ref()
    }

    #[must_use]
    pub const fn credential_recovery_attempted(&self) -> bool {
        self.credential_recovery_attempted
    }

    #[must_use]
    pub const fn account_scope(&self) -> Option<&Arc<crate::account::scope::FrozenAccountScope>> {
        self.account_scope.as_ref()
    }
}

/// 请求中 Provider 账号绑定状态的唯一归属
///
/// `turn_state` 等 opaque 状态只能发送给创建它的 Provider 与账号；
/// Core 在首次真实选号后冻结该事实，Provider 据此决定是否清理跨账号状态
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderAccountStateOwner {
    provider: ProviderKind,
    account: ProviderAccountId,
}

impl ProviderAccountStateOwner {
    #[must_use]
    pub const fn new(provider: ProviderKind, account: ProviderAccountId) -> Self {
        Self { provider, account }
    }

    #[must_use]
    pub fn from_continuation(pin: &NativeContinuationPin) -> Self {
        Self::new(pin.provider().clone(), pin.account().clone())
    }

    #[must_use]
    pub fn matches(&self, provider: &ProviderKind, account: &ProviderAccountId) -> bool {
        self.provider == *provider && self.account == *account
    }

    #[must_use]
    pub const fn provider(&self) -> &ProviderKind {
        &self.provider
    }

    #[must_use]
    pub const fn account(&self) -> &ProviderAccountId {
        &self.account
    }
}

/// 只能由客户端携带完整历史恢复的换号原因
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientReplayTrigger {
    RetryAfterExceeded,
    AccountQueueTimeout,
}

/// 当前 attempt 对 previous-response 的唯一处理方式
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContinuationAttempt {
    /// 没有 previous-response
    None,
    /// 使用 Store 解析出的原生 handle 与账号绑定
    Native,
    /// 在原账号上执行 Provider 定义的恢复
    ///
    /// 只有持有可携带 transcript 的 Provider 才能清除 native handle 后重放；
    /// 只持有 opaque state 的 Provider 必须保留 continuation 依赖或返回客户端错误
    ReplayOwner,
    /// 允许选择其他账号并执行 Provider 定义的恢复
    ///
    /// 该枚举本身不证明客户端 input 完整，也不授权 Provider 清除 previous-response
    ReplayAny,
    /// 仅迁移账号绑定，随后要求客户端携带完整历史重放；不得发送当前增量输入
    RotateForClientReplay(ClientReplayTrigger),
}

impl ContinuationAttempt {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Native => "native",
            Self::ReplayOwner => "replay_owner",
            Self::ReplayAny => "replay_any",
            Self::RotateForClientReplay(_) => "rotate_for_client_replay",
        }
    }
}

/// 插件模型绑定使用同一组 Key、分组、调用链与模型事实。
#[derive(Clone, Copy)]
pub struct ModelRouteScope<'a> {
    pub client_api_key: &'a crate::policy::ClientApiKeyId,
    pub account_groups: &'a [crate::routing::AccountGroupId],
    pub extensions: &'a extensions::ExtensionCallScope,
    pub model: &'a str,
}

impl<'a> ModelRouteScope<'a> {
    fn for_attempt(
        context: &'a AttemptContext,
        upstream: &'a crate::routing::UpstreamModelId,
    ) -> Self {
        Self {
            client_api_key: context.client_api_key_ref(),
            account_groups: context.account_group_ids(),
            extensions: context.extension_scope(),
            model: context
                .requested_model()
                .map_or(upstream.as_str(), |model| model.as_str()),
        }
    }
}

/// Provider 每次执行可见的 request-local context
#[derive(Debug, Clone)]
pub struct RequestAttemptContext {
    account_error_protection: Option<account_protection::ProtectionContext>,
    request_body_limit: Option<usize>,
    lease_metadata: Option<Arc<crate::provider_ports::ProviderLeaseMetadata>>,
    response_control: Option<response_control::ResponseControl>,
    prompt_rewrite_rules: Option<Arc<crate::settings::prompt_rewrite::ProviderPromptRules>>,
    pricing: Arc<crate::metering::PricingOverrides>,
    request_profile: Option<crate::account::OpaqueProviderData>,
    openai_websocket_pool: crate::settings::OpenAiWebSocketPoolSettings,
    openai_request_settings: crate::settings::OpenAiRequestSettings,
    request_location: Option<crate::account::RequestLocation>,
    privacy: Option<Arc<dyn crate::settings::privacy::CompiledPrivacyPolicy>>,
    request_id: ModelRequestId,
    client_api_key_ref: ClientApiKeyId,
    timing_started_at: Instant,
    trace: crate::diagnostics::TraceContext,
    concurrency_wait_budget: crate::concurrency::ConcurrencyWaitBudget,
    connection_budget: connection::ConnectionBudget,
    request_policy: Option<policy::RequestPolicyContext>,
    execution_effects: Option<Arc<nested::ExecutionEffects>>,
    middleware: Option<middleware::FrozenMiddlewarePlan>,
    upstream_adapters: Option<upstream_adapter::FrozenUpstreamAdapterPlan>,
    requested_model: Option<PublicModelId>,
    account_group_ids: Arc<[crate::account::scope::AccountGroupId]>,
    endpoint: String,
    client_transport: execution::ClientTransport,
    extension_scope: extensions::ExtensionCallScope,
}

impl RequestAttemptContext {
    fn with_account_error_protection(
        mut self,
        protection: Option<account_protection::ProtectionContext>,
    ) -> Self {
        self.account_error_protection = protection;
        self
    }

    #[must_use]
    pub const fn with_request_body_limit(mut self, bytes: usize) -> Self {
        self.request_body_limit = Some(bytes);
        self
    }

    #[must_use]
    pub fn with_lease_metadata(
        mut self,
        metadata: Arc<crate::provider_ports::ProviderLeaseMetadata>,
    ) -> Self {
        self.lease_metadata = Some(metadata);
        self
    }

    #[must_use]
    pub fn with_requested_model(mut self, model: Option<PublicModelId>) -> Self {
        self.requested_model = model;
        self
    }

    #[must_use]
    pub fn with_upstream_adapters(
        mut self,
        plan: Option<upstream_adapter::FrozenUpstreamAdapterPlan>,
    ) -> Self {
        self.upstream_adapters = plan;
        self
    }

    #[must_use]
    pub fn with_response_control(
        mut self,
        control: Option<response_control::ResponseControl>,
    ) -> Self {
        self.response_control = control;
        self
    }

    #[must_use]
    pub fn with_prompt_rewrite_rules(
        mut self,
        rules: Option<Arc<crate::settings::prompt_rewrite::ProviderPromptRules>>,
    ) -> Self {
        self.prompt_rewrite_rules = rules;
        self
    }

    #[must_use]
    pub fn with_pricing(mut self, pricing: Arc<crate::metering::PricingOverrides>) -> Self {
        self.pricing = pricing;
        self
    }

    #[must_use]
    pub fn with_request_profile(
        mut self,
        profile: Option<crate::account::OpaqueProviderData>,
    ) -> Self {
        self.request_profile = profile;
        self
    }

    #[must_use]
    pub fn with_privacy(
        mut self,
        privacy: Option<Arc<dyn crate::settings::privacy::CompiledPrivacyPolicy>>,
    ) -> Self {
        self.privacy = privacy;
        self
    }

    #[must_use]
    pub fn with_openai_websocket_pool(
        mut self,
        settings: crate::settings::OpenAiWebSocketPoolSettings,
    ) -> Self {
        self.openai_websocket_pool = settings;
        self
    }

    #[must_use]
    pub fn with_openai_request_settings(
        mut self,
        settings: crate::settings::OpenAiRequestSettings,
    ) -> Self {
        self.openai_request_settings = settings;
        self
    }

    #[must_use]
    pub fn with_request_location(
        mut self,
        location: Option<crate::account::RequestLocation>,
    ) -> Self {
        self.request_location = location;
        self
    }

    #[must_use]
    pub fn new(request_id: ModelRequestId, client_api_key_ref: ClientApiKeyId) -> Self {
        Self {
            account_error_protection: None,
            response_control: None,
            request_body_limit: None,
            lease_metadata: None,
            request_id,
            client_api_key_ref,
            request_profile: None,
            prompt_rewrite_rules: None,
            pricing: Arc::default(),
            openai_websocket_pool: Default::default(),
            openai_request_settings: Default::default(),
            request_location: None,
            privacy: None,
            timing_started_at: Instant::now(),
            trace: crate::diagnostics::TraceContext::default(),
            concurrency_wait_budget: crate::concurrency::ConcurrencyWaitBudget::default(),
            connection_budget: connection::ConnectionBudget::default(),
            request_policy: None,
            execution_effects: None,
            middleware: None,
            upstream_adapters: None,
            requested_model: None,
            account_group_ids: Arc::from([]),
            endpoint: String::new(),
            client_transport: execution::ClientTransport::InternalProbe,
            extension_scope: extensions::ExtensionCallScope::default(),
        }
    }

    #[must_use]
    pub fn with_trace(mut self, trace: crate::diagnostics::TraceContext) -> Self {
        self.trace = trace;
        self
    }

    /// 传递本次请求已经消耗的排队预算，不能在新 attempt 中重置
    #[must_use]
    pub fn with_concurrency_wait_budget(
        mut self,
        budget: crate::concurrency::ConcurrencyWaitBudget,
    ) -> Self {
        self.concurrency_wait_budget = budget;
        self
    }

    /// 传递请求内共享的连接恢复预算
    #[must_use]
    pub fn with_connection_budget(mut self, budget: connection::ConnectionBudget) -> Self {
        self.connection_budget = budget;
        self
    }

    /// 覆盖本次请求的单调计时原点
    #[must_use]
    pub fn with_timing_started_at(mut self, timing_started_at: Instant) -> Self {
        self.timing_started_at = timing_started_at;
        self
    }

    /// 附着与发布视图同代次的请求策略；诊断与无插件路径保持 `None`
    #[must_use]
    pub fn with_request_policy(mut self, policy: Option<policy::RequestPolicyContext>) -> Self {
        self.request_policy = policy;
        self
    }

    /// 附着本次逻辑请求共享的外部副作用水位；不会传给 Provider 或插件 wire
    #[must_use]
    pub fn with_execution_effects(
        mut self,
        effects: Option<Arc<nested::ExecutionEffects>>,
    ) -> Self {
        self.execution_effects = effects;
        self
    }

    /// 附着与路由快照同代次的 attempt 中间件及可信绑定事实
    #[must_use]
    pub fn with_middleware(
        mut self,
        middleware: Option<middleware::FrozenMiddlewarePlan>,
        account_group_ids: Arc<[crate::account::scope::AccountGroupId]>,
        endpoint: String,
        client_transport: execution::ClientTransport,
    ) -> Self {
        self.middleware = middleware;
        self.account_group_ids = account_group_ids;
        self.endpoint = endpoint;
        self.client_transport = client_transport;
        self
    }

    #[must_use]
    pub fn with_extension_scope(mut self, extension_scope: extensions::ExtensionCallScope) -> Self {
        self.extension_scope = extension_scope;
        self
    }

    #[must_use]
    pub const fn request_id(&self) -> &ModelRequestId {
        &self.request_id
    }

    #[must_use]
    pub const fn client_api_key_ref(&self) -> &ClientApiKeyId {
        &self.client_api_key_ref
    }

    /// 返回贯穿本次请求的单调计时原点
    #[must_use]
    pub const fn timing_started_at(&self) -> Instant {
        self.timing_started_at
    }

    #[must_use]
    pub const fn request_policy(&self) -> Option<&policy::RequestPolicyContext> {
        self.request_policy.as_ref()
    }

    #[must_use]
    pub const fn extension_scope(&self) -> &extensions::ExtensionCallScope {
        &self.extension_scope
    }

    #[must_use]
    pub const fn middleware(&self) -> Option<&middleware::FrozenMiddlewarePlan> {
        self.middleware.as_ref()
    }

    #[must_use]
    pub fn account_group_ids(&self) -> &[crate::account::scope::AccountGroupId] {
        &self.account_group_ids
    }

    #[must_use]
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    #[must_use]
    pub const fn client_transport(&self) -> execution::ClientTransport {
        self.client_transport
    }
}

/// Provider 每次执行可见的 request-local context
#[derive(Debug, Clone)]
pub struct AttemptContext {
    request: RequestAttemptContext,
    provider_http_sequence: Option<Arc<std::sync::OnceLock<u64>>>,
    journal: Option<Arc<dyn budget::ClientChargeJournal>>,
    attempt_index: NonZeroU32,
    deadline: Deadline,
    account_selection_policy: AccountSelectionPolicy,
    account: AccountAttemptContext,
    account_relation: AccountRelation,
    continuation: Option<ContinuationBinding>,
    continuation_attempt: ContinuationAttempt,
    transport: AttemptTransport,
    history_unavailable: bool,
    continuation_retry_after_limit: Option<Duration>,
    cancellation: CancellationToken,
}

impl AttemptContext {
    /// 同一 Provider HTTP 操作的各次尝试共用首次取得的顺序号
    ///
    /// # Errors
    ///
    /// Provider 取得顺序号失败时返回原错误
    pub async fn provider_http_sequence(
        &self,
        allocate: impl Future<Output = Result<u64, ProviderError>>,
    ) -> Result<u64, ProviderError> {
        let Some(sequence) = &self.provider_http_sequence else {
            return allocate.await;
        };
        if let Some(value) = sequence.get() {
            return Ok(*value);
        }
        let value = allocate.await?;
        Ok(*sequence.get_or_init(|| value))
    }

    /// 账号队首在申请容量前复核登记时冻结的准入版本
    pub async fn verify_admission_revision(&self) -> Result<(), ProviderError> {
        if let Some(journal) = &self.journal {
            journal
                .verify_revision()
                .await
                .map_err(admission_unavailable)?;
        }
        Ok(())
    }

    #[must_use]
    pub const fn request_body_limit(&self) -> Option<usize> {
        self.request.request_body_limit
    }

    #[must_use]
    pub fn lease_metadata(&self) -> Option<Arc<crate::provider_ports::ProviderLeaseMetadata>> {
        self.request.lease_metadata.clone()
    }

    #[must_use]
    pub fn execution_effects(&self) -> Option<Arc<nested::ExecutionEffects>> {
        self.request.execution_effects.as_ref().map(Arc::clone)
    }

    #[must_use]
    pub const fn requested_model(&self) -> Option<&PublicModelId> {
        self.request.requested_model.as_ref()
    }

    /// 从本次请求冻结的发布代次选择上游适配器；不建立连接、不重新选号
    pub fn upstream_adapter(
        &self,
        provider: &ProviderKind,
        model: &UpstreamModelId,
    ) -> Result<upstream_adapter::UpstreamAdapterSelection, ProviderError> {
        let account = self
            .required_account()
            .or_else(|| match self.continuation_attempt() {
                ContinuationAttempt::Native => self
                    .continuation()
                    .and_then(continuation::ContinuationBinding::pinned)
                    .map(|pin| pin.account()),
                ContinuationAttempt::ReplayOwner => self
                    .account_state_owner()
                    .filter(|owner| owner.provider() == provider)
                    .map(|owner| owner.account()),
                ContinuationAttempt::None
                | ContinuationAttempt::ReplayAny
                | ContinuationAttempt::RotateForClientReplay(_) => None,
            });
        self.request.upstream_adapters.as_ref().map_or(
            Ok(upstream_adapter::UpstreamAdapterSelection::Native),
            |plan| plan.select(ModelRouteScope::for_attempt(self, model), provider, account),
        )
    }

    /// 账号候选资格检查和最终执行解析使用同一冻结计划，不调用插件进程
    pub fn upstream_adapter_for_account(
        &self,
        provider: &ProviderKind,
        model: &UpstreamModelId,
        account: &ProviderAccountId,
    ) -> Result<Option<Arc<dyn upstream_adapter::UpstreamAdapter>>, ProviderError> {
        self.request
            .upstream_adapters
            .as_ref()
            .map_or(Ok(None), |plan| {
                match plan.select(
                    ModelRouteScope::for_attempt(self, model),
                    provider,
                    Some(account),
                )? {
                    upstream_adapter::UpstreamAdapterSelection::Native => Ok(None),
                    upstream_adapter::UpstreamAdapterSelection::Adapter(adapter) => {
                        Ok(Some(adapter))
                    }
                    // 已知账号的解析必须给出最终执行端，不能绕过资格检查进入原生路径
                    upstream_adapter::UpstreamAdapterSelection::PendingAccount => Err(
                        ProviderError::new(ProviderErrorKind::Protocol, UpstreamSendState::NotSent),
                    ),
                }
            })
    }

    #[must_use]
    pub fn account_group_ids(&self) -> &[crate::account::scope::AccountGroupId] {
        &self.request.account_group_ids
    }

    #[must_use]
    pub const fn client_transport(&self) -> execution::ClientTransport {
        self.request.client_transport
    }

    #[must_use]
    pub fn endpoint(&self) -> &str {
        self.request.endpoint()
    }

    /// 原生响应可交付可替换前导事件；中间件可能改变其输出语义
    #[must_use]
    pub fn allows_replayable_prelude(&self) -> bool {
        self.request
            .middleware
            .as_ref()
            .is_none_or(middleware::FrozenMiddlewarePlan::allows_replayable_prelude)
    }

    #[must_use]
    pub fn response_control(&self) -> Option<&response_control::ResponseControl> {
        self.request.response_control.as_ref()
    }

    #[must_use]
    pub fn pricing(&self) -> &crate::metering::PricingOverrides {
        &self.request.pricing
    }

    /// 本次逻辑请求首次解析的 Provider 身份，换号及传输重试保持不变
    #[must_use]
    pub const fn request_profile(&self) -> Option<&crate::account::OpaqueProviderData> {
        self.request.request_profile.as_ref()
    }

    #[must_use]
    pub fn fast_mode_for_account(
        &self,
        account: &ProviderAccountId,
        upstream_model: &str,
    ) -> FastMode {
        self.account_scope().map_or(FastMode::Default, |scope| {
            scope.fast_mode_for_account(account, upstream_model)
        })
    }

    #[must_use]
    pub fn privacy(&self) -> Option<Arc<dyn crate::settings::privacy::CompiledPrivacyPolicy>> {
        self.request.privacy.clone()
    }

    #[must_use]
    pub const fn request_location(&self) -> Option<&crate::account::RequestLocation> {
        self.request.request_location.as_ref()
    }

    #[must_use]
    pub const fn openai_websocket_pool(&self) -> &crate::settings::OpenAiWebSocketPoolSettings {
        &self.request.openai_websocket_pool
    }

    #[must_use]
    pub const fn openai_request_settings(&self) -> &crate::settings::OpenAiRequestSettings {
        &self.request.openai_request_settings
    }

    /// 当前 attempt 的诊断关联；克隆后可传给后台 transport 任务
    #[must_use]
    pub fn trace(&self) -> crate::diagnostics::TraceContext {
        self.request.trace.attempt(self.attempt_index.get())
    }

    #[must_use]
    pub fn new(
        request: RequestAttemptContext,
        attempt_index: NonZeroU32,
        deadline: impl Into<Deadline>,
        account_selection_policy: AccountSelectionPolicy,
        account: AccountAttemptContext,
        continuation: Option<ContinuationBinding>,
        cancellation: CancellationToken,
    ) -> Self {
        let continuation_attempt = if continuation.is_some() {
            ContinuationAttempt::Native
        } else {
            ContinuationAttempt::None
        };
        Self {
            request,
            provider_http_sequence: None,
            journal: None,
            attempt_index,
            deadline: deadline.into(),
            account_selection_policy,
            account,
            continuation,
            continuation_attempt,
            transport: AttemptTransport::Default,
            history_unavailable: false,
            account_relation: AccountRelation::Unknown,
            continuation_retry_after_limit: None,
            cancellation,
        }
    }

    /// 本请求已因历史不可用进入传输恢复，不能再用上游历史缩减原始输入
    #[must_use]
    pub const fn history_unavailable(&self) -> bool {
        self.history_unavailable
    }

    /// 覆盖本次 attempt 的 continuation 恢复方式
    #[must_use]
    pub const fn with_continuation_attempt(
        mut self,
        continuation_attempt: ContinuationAttempt,
    ) -> Self {
        self.continuation_attempt = continuation_attempt;
        self
    }

    /// 仅在原生续接还有同账号退避预算和配置间隔时传入等待上限
    #[must_use]
    pub const fn with_continuation_retry_after_limit(mut self, limit: Option<Duration>) -> Self {
        self.continuation_retry_after_limit = limit;
        self
    }

    #[must_use]
    pub const fn continuation_backoff_enabled(&self) -> bool {
        self.continuation_retry_after_limit.is_some()
    }

    /// 供 Provider 在释放续接资源前预判，最终仍须通过发送、交付和重试预算检查
    #[must_use]
    pub fn allows_continuation_backoff(&self, error: &ProviderError) -> bool {
        self.continuation_retry_after_limit.is_some_and(|limit| {
            !error.same_account_retry_blocked()
                && !error.retry_is_prohibited()
                && retry::retry_after_limit_policy(error, limit)
                    == Some(error::RetryAfterLimitPolicy::UseOverloadAction)
        })
    }

    /// 覆盖本次 attempt 的 Provider 传输档位
    #[must_use]
    pub const fn with_transport(mut self, transport: AttemptTransport) -> Self {
        self.transport = transport;
        self
    }

    #[must_use]
    pub const fn request_id(&self) -> &ModelRequestId {
        self.request.request_id()
    }

    /// 使用入口记录的请求时间，避免跨尝试重建响应身份时发生漂移
    #[must_use]
    pub fn request_started_at(&self) -> SystemTime {
        self.request
            .lease_metadata
            .as_ref()
            .map_or_else(SystemTime::now, |metadata| metadata.started_at)
    }

    /// 返回隔离 Provider 会话与缓存身份的下游租户引用
    #[must_use]
    pub const fn client_api_key_ref(&self) -> &ClientApiKeyId {
        self.request.client_api_key_ref()
    }

    /// 返回本次请求统一的单调计时原点
    #[must_use]
    pub const fn timing_started_at(&self) -> Instant {
        self.request.timing_started_at()
    }

    /// 返回同一次请求冻结的插件策略上下文
    #[must_use]
    pub const fn request_policy_context(&self) -> Option<&policy::RequestPolicyContext> {
        self.request.request_policy()
    }

    #[must_use]
    pub const fn extension_scope(&self) -> &extensions::ExtensionCallScope {
        self.request.extension_scope()
    }

    /// 计数由 Provider 解开入站封套后在现有正文上应用同一份规则
    pub fn rewrite_count_prompt(
        &self,
        protocol: &str,
        body: &mut serde_json::Map<String, serde_json::Value>,
    ) {
        if let Some(rules) = &self.request.prompt_rewrite_rules
            && let Some(edit) = gateway_protocol::prompt_rewrite::plan(protocol, body, |text| {
                rules.replace_prefix(text)
            })
        {
            edit.apply(body);
        }
    }

    /// 选号前只查询本次尝试是否命中冻结的中间件计划，实际执行仍需持有账号租约
    #[must_use]
    pub fn matches_attempt_middleware(
        &self,
        operation: crate::operation::OperationKind,
        provider: &ProviderKind,
        model: Option<String>,
        account_id: &ProviderAccountId,
    ) -> bool {
        self.request.middleware.as_ref().is_some_and(|plan| {
            plan.matches_request(&self.middleware_context(
                middleware::MiddlewareMount::Attempt,
                Some(operation),
                provider.clone(),
                model,
                account_id.clone(),
            ))
        })
    }

    /// 在已选账号并持有其 lease 后，以 owned terminal 执行本次 retry 的中间件链
    ///
    /// terminal 返回的 stream 仍须保持 cold；中间件不能取得 credential、发送状态、
    /// canonical usage/cost 或结算所有权
    pub async fn execute_middleware(
        &self,
        operation: crate::operation::Operation,
        provider: ProviderKind,
        model: Option<String>,
        account_id: ProviderAccountId,
        terminal: provider::ProviderMiddlewareTerminal,
    ) -> Result<provider::ProviderStream, ProviderError> {
        // 入口已校验原请求，此处复查中间件最终提交的 operation，每次重试均生效
        let terminal: provider::ProviderMiddlewareTerminal = if let Some(scope) = self
            .account_scope()
            .filter(|scope| scope.needs_generation_filter())
        {
            let scope = Arc::clone(scope);
            let selected = account_id.clone();
            let upstream_model = model.clone();
            Box::new(move |operation, headers| {
                Box::pin(async move {
                    group_permissions::scope_for_operation(
                        &scope,
                        &operation,
                        &headers,
                        Some((&selected, upstream_model.as_deref())),
                    )
                    .map_err(ProviderError::group_feature_denied)?;
                    terminal(operation, headers).await
                })
            })
        } else {
            terminal
        };
        let terminal = match (&operation, &self.request.prompt_rewrite_rules) {
            (crate::operation::Operation::Generate(_), Some(rules)) => {
                prompt_rewrite::wrap(terminal, rules)
            }
            _ => terminal,
        };
        // 保护观察真正的 Provider terminal，先于 attempt 中间件的响应改写
        let terminal: provider::ProviderMiddlewareTerminal =
            if let Some(protection) = self.request.account_error_protection.clone() {
                Box::new(move |operation, headers| {
                    Box::pin(async move {
                        let stream = terminal(operation, headers).await?;
                        Ok(stream
                            .with_account_error_protection(
                                protection.store,
                                protection.policy,
                                protection.revision,
                            )
                            .await)
                    })
                })
            } else {
                terminal
            };
        let context = self.middleware_context(
            middleware::MiddlewareMount::Attempt,
            Some(operation.kind()),
            provider,
            model,
            account_id,
        );
        provider::execute_attempt_middleware(
            self.request.middleware.as_ref(),
            context,
            operation,
            self.request.client_transport,
            terminal,
        )
        .await
    }

    /// 为当前实际账号冻结出站准备链，无此阶段时保留 Provider 原生路径
    #[must_use]
    pub fn outbound_middleware(
        &self,
        provider: ProviderKind,
        model: Option<String>,
        account_id: ProviderAccountId,
    ) -> Option<middleware::outbound::Pipeline> {
        let plan = self.request.middleware.as_ref()?;
        let context = self.middleware_context(
            middleware::MiddlewareMount::Outbound,
            None,
            provider,
            model,
            account_id,
        );
        plan.has_outbound(&context)
            .then(|| middleware::outbound::Pipeline::new(plan.clone(), context))
    }

    /// 合并原生续接、请求状态和 Provider 私有会话的归属，任一冲突都按跨账号处理
    #[must_use]
    pub fn state_owner_relation(
        &self,
        provider: &ProviderKind,
        account: &ProviderAccountId,
        provider_session_matches: Option<bool>,
    ) -> AccountRelation {
        let pinned = self.continuation().and_then(ContinuationBinding::pinned);
        let matches = [
            pinned.map(|owner| owner.matches(provider, account)),
            self.account_state_owner()
                .map(|owner| owner.matches(provider, account)),
            provider_session_matches,
        ];
        if matches.contains(&Some(false)) {
            AccountRelation::Different
        } else if matches.contains(&Some(true)) {
            AccountRelation::Same
        } else {
            AccountRelation::Unknown
        }
    }

    /// Provider 取得租约后冻结，当前 attempt 与其所有出站准备共用
    #[must_use]
    pub const fn with_account_relation(mut self, relation: AccountRelation) -> Self {
        self.account_relation = relation;
        self
    }

    fn middleware_context(
        &self,
        mount: middleware::MiddlewareMount,
        operation: Option<crate::operation::OperationKind>,
        provider: ProviderKind,
        model: Option<String>,
        account_id: ProviderAccountId,
    ) -> middleware::MiddlewareContext {
        middleware::MiddlewareContext::new(
            middleware::MiddlewareTarget {
                request_id: self.request.request_id.clone(),
                mount,
                attempt_index: Some(self.attempt_index),
                operation,
                endpoint: self.request.endpoint.clone(),
                transport: self.request.client_transport,
                provider: Some(provider),
                model,
                account_id: Some(account_id),
            },
            middleware::MiddlewareAuthority {
                client_key_id: self.request.client_api_key_ref.clone(),
                account_group_ids: Arc::clone(&self.request.account_group_ids),
                cancellation: self.cancellation.clone(),
                deadline: self.deadline,
                extension_scope: self.request.extension_scope.clone(),
                execution_effects: self.request.execution_effects.as_ref().map(Arc::clone),
            },
        )
        .with_account_relation(self.account_relation)
        .with_request_body_limit(self.request.request_body_limit)
    }

    #[must_use]
    pub const fn attempt_index(&self) -> NonZeroU32 {
        self.attempt_index
    }

    #[must_use]
    pub const fn deadline(&self) -> Deadline {
        self.deadline
    }

    /// 返回账号选择与后续重试共用的排队预算
    #[must_use]
    pub const fn concurrency_wait_budget(&self) -> &crate::concurrency::ConcurrencyWaitBudget {
        &self.request.concurrency_wait_budget
    }

    #[must_use]
    pub const fn account_selection_policy(&self) -> AccountSelectionPolicy {
        self.account_selection_policy
    }

    #[must_use]
    pub const fn excluded_accounts(&self) -> &BTreeSet<ProviderAccountId> {
        self.account.excluded_accounts()
    }

    #[must_use]
    pub fn excludes_proxy(&self, proxy: Option<&crate::account::OutboundProxy>) -> bool {
        !self.account.excluded_proxy_endpoints.is_empty()
            && proxy.is_some_and(|proxy| {
                self.account
                    .excluded_proxy_endpoints
                    .iter()
                    .any(|endpoint| proxy.matches_endpoint(endpoint))
            })
    }

    /// 管理端诊断或请求局部恢复 attempt 强制使用的唯一账号
    #[must_use]
    pub const fn required_account(&self) -> Option<&ProviderAccountId> {
        self.account.required_account()
    }

    #[must_use]
    pub const fn account_state_owner(&self) -> Option<&ProviderAccountStateOwner> {
        self.account.state_owner()
    }

    /// 同一请求是否已经为当前固定账号执行过一次 OAuth 恢复
    #[must_use]
    pub const fn credential_recovery_attempted(&self) -> bool {
        self.account.credential_recovery_attempted()
    }

    /// 管理端固定账号诊断会跳过本地可用性投影，保留全部租约约束
    #[must_use]
    pub const fn is_diagnostic_required_account(&self) -> bool {
        self.account_eligibility().bypasses_local_eligibility()
    }

    #[must_use]
    pub const fn account_eligibility(&self) -> AccountEligibilityPolicy {
        self.account.eligibility
    }

    /// Provider 解析出端点所需功能后，只能进一步收窄本次尝试的账号范围
    pub fn require_group_feature(
        &mut self,
        feature: crate::account::GroupFeature,
    ) -> Result<(), ProviderError> {
        if let Some(scope) = &mut self.account.account_scope
            && !scope.common_permissions().allows(feature)
        {
            *scope = Arc::new(
                scope
                    .for_feature(feature)
                    .map_err(ProviderError::group_feature_denied)?,
            );
        }
        Ok(())
    }

    /// 当前路由候选的冻结账号范围；管理端诊断为 `None`
    #[must_use]
    pub const fn account_scope(&self) -> Option<&Arc<crate::account::scope::FrozenAccountScope>> {
        self.account.account_scope()
    }

    #[must_use]
    pub const fn continuation(&self) -> Option<&ContinuationBinding> {
        self.continuation.as_ref()
    }

    #[must_use]
    pub const fn continuation_attempt(&self) -> ContinuationAttempt {
        self.continuation_attempt
    }

    #[must_use]
    pub const fn connection_budget(&self) -> &connection::ConnectionBudget {
        &self.request.connection_budget
    }

    /// 返回本次 attempt 的 Provider 传输档位
    #[must_use]
    pub const fn transport(&self) -> AttemptTransport {
        self.transport
    }

    #[must_use]
    pub const fn cancellation(&self) -> &CancellationToken {
        &self.cancellation
    }

    /// 使用冻结策略选择账号；没有匹配策略时委托现有 `AccountSelector`
    pub async fn select_account<'a>(
        &self,
        provider: &ProviderKind,
        model: Option<&str>,
        candidates: &'a [AccountCandidate],
        context: &mut AccountSelectionContext,
        ownership: policy::AccountScheduleOwnership<'_>,
    ) -> Result<Option<AccountSelection<'a>>, policy::AccountPolicyError> {
        match self.request.request_policy() {
            Some(policy) => {
                policy
                    .select_account(
                        self.attempt_index,
                        provider,
                        model,
                        candidates,
                        context,
                        ownership,
                    )
                    .await
            }
            None => Ok(crate::account::AccountSelector.select(candidates, context)),
        }
    }
}

/// 创建唯一 `model_requests` 行所需的入口事实
#[derive(Debug, Clone)]
pub struct NewModelRequest {
    pub client_api_key_name_snapshot: Option<String>,
    pub id: ModelRequestId,
    pub client_api_key_ref: ClientApiKeyId,
    pub config_revision: ConfigRevision,
    pub routing: crate::routing::AccountRoutingSnapshot,
    pub protocol: String,
    pub operation: OperationKind,
    pub endpoint: String,
    pub client_transport: String,
    pub requested_model: Option<PublicModelId>,
    pub client_ip: Option<IpAddr>,
    pub user_agent: Option<String>,
    pub reasoning_effort: Option<String>,
    pub reasoning_preset: Option<String>,
    pub request_kind: Option<String>,
    pub subagent_kind: Option<String>,
    pub compact: bool,
    pub continuation: provider::ContinuationRequestObservation,
    pub image_generation_requested: bool,
    /// Client Key 准入判定的完整耗时；内部探测不经过该阶段
    pub admission_decision_ms: Option<u64>,
    pub started_at: SystemTime,
    /// 可选执行截止；Store 将其投影为可续期的异常回收期限
    pub deadline_at: Deadline,
}

/// 每次真实上游发送前对同一 `model_requests` 行的更新
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptRecord {
    /// 客户端显式档位优先，否则使用本次选定账号的目录默认值
    pub reasoning_effort: Option<String>,
    pub account_snapshot: Option<crate::account::AccountHistorySnapshot>,
    pub request_id: ModelRequestId,
    pub attempt_count: NonZeroU32,
    pub trigger: AttemptTrigger,
    pub provider_kind: ProviderKind,
    pub provider_account_ref: Option<ProviderAccountId>,
    pub upstream_model_id: Option<UpstreamModelId>,
    pub upstream_transport: String,
    pub http_version: Option<String>,
    /// 本 attempt 从进入 Provider 选择器到持有账号 lease 的等待
    pub account_selection_wait_ms: Option<u64>,
    /// 选择成功后（含当前请求）的请求级账号池容量快照
    pub capacity_used_slots: Option<u64>,
    pub capacity_total_slots: Option<u64>,
}

/// 需要解释换号的中间失败
#[derive(Debug)]
pub struct IntermediateFailure {
    pub account_snapshot: Option<crate::account::AccountHistorySnapshot>,
    pub request_id: ModelRequestId,
    pub attempt_index: NonZeroU32,
    pub trigger: AttemptTrigger,
    pub provider_kind: ProviderKind,
    pub account_id: Option<ProviderAccountId>,
    pub upstream_model_id: Option<UpstreamModelId>,
    pub upstream_status_code: Option<u16>,
    pub upstream_request_id: Option<String>,
    pub error: ProviderError,
    pub latency: Duration,
}

/// 执行前拒绝只记录一次，Key 限流保留请求快照，其他拒绝仅记录运维事件
#[derive(Debug)]
pub enum EntryRejection {
    KeyLimit {
        request: Box<NewModelRequest>,
        limit: admission::KeyLimit,
        completed_at: SystemTime,
    },
    Operational {
        request_id: ModelRequestId,
        client_key_id: ClientApiKeyId,
        error: GatewayError,
        latency: Duration,
    },
}

/// 不属于任何 `model_requests` 行的管理端账号探测失败
#[derive(Debug)]
pub struct ProbeFailure {
    pub provider_kind: ProviderKind,
    pub account_id: ProviderAccountId,
    pub upstream_model_id: UpstreamModelId,
    pub error: ProviderError,
    pub latency: Duration,
}

/// 请求与上游响应的耗时事实，统一以毫秒保存但不提高来源精度
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelRequestTimings {
    pub transport_decision_wait_ms: Option<u64>,
    pub connect_ms: Option<u64>,
    pub headers_ms: Option<u64>,
    pub first_event_ms: Option<u64>,
    pub first_reasoning_ms: Option<u64>,
    pub first_text_ms: Option<u64>,
    pub first_token_ms: Option<u64>,
    pub provider_processing_ms: Option<u64>,
    pub upstream_response_ms: Option<u64>,
    pub upstream_api_overhead_ms: Option<f64>,
    pub upstream_engine_ms: Option<f64>,
    pub upstream_model_ttft_ms: Option<f64>,
    pub upstream_model_generation_ms: Option<f64>,
    pub upstream_pre_visible_inference_ms: Option<f64>,
    pub latency_ms: Option<u64>,
}

/// 终态失败的 Provider 结构化连接与 continuation 观测
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelRequestFailureObservation {
    pub continuation_unavailable_reason: Option<String>,
    pub upstream_connection: Option<ProviderConnectionObservation>,
}

/// 单行模型请求的终态写回
#[derive(Debug)]
pub struct ModelRequestFinalization {
    pub request_id: ModelRequestId,
    pub outcome: ExecutionOutcome,
    pub send_state: UpstreamSendState,
    pub attempt_count: u32,
    pub downstream_committed_at: Option<SystemTime>,
    pub client_status_code: Option<u16>,
    pub client_response_id: Option<String>,
    pub upstream_status_code: Option<u16>,
    pub upstream_request_id: Option<String>,
    pub upstream_response_id: Option<String>,
    pub upstream_transport: Option<String>,
    pub session_transport_recovery: Option<observation::SessionTransportRecovery>,
    pub http_version: Option<String>,
    pub websocket_pool: Option<String>,
    pub service_tier: Option<String>,
    /// Provider 已筛选的专有观测 JSON；Core 不解释字段
    pub provider_metadata_json: Option<String>,
    /// 请求全程的有界诊断快照，跨 Provider 与重试保留
    pub diagnostic_trace_json: Option<String>,
    pub error: Option<GatewayError>,
    pub provider_error_code: Option<String>,
    /// Provider 返回的原始错误正文或 WebSocket close/error frame
    pub error_details: Option<String>,
    pub failure_observation: ModelRequestFailureObservation,
    pub retry_after_ms: Option<u64>,
    pub usage: Usage,
    pub image_generation_succeeded: Option<bool>,
    pub cost: CostEstimate,
    pub timings: ModelRequestTimings,
    pub completed_at: SystemTime,
}

/// 按过期恢复租约收敛的 running 请求数
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    pub requests: u64,
}

/// `model_requests` 与必要 `ops_events` 的唯一 Core port
#[async_trait]
pub trait ExecutionStore: Send + Sync {
    /// 会话持有期间刷新异常回收期限，结束或 Drop 后停止；观测失败不取消执行
    /// initial_ttl 是新记录创建时已覆盖的租期，接管未知剩余租期的记录时传 None
    fn maintain_request(
        &self,
        _request_id: &ModelRequestId,
        _deadline: Deadline,
        _initial_ttl: Option<Duration>,
    ) -> Box<dyn LeaseGuard> {
        Box::new(())
    }

    async fn create_model_request(&self, request: NewModelRequest) -> Result<(), StoreError>;
    async fn record_attempt(&self, attempt: AttemptRecord) -> Result<(), StoreError>;
    /// 请求插入与首次 attempt 合并持久化；两者写同一行，支持合并写的
    /// store 可覆写为单次往返，缩短首 token 前的关键路径
    ///
    /// 覆写实现应保证原子性：默认的两步实现里第二步失败会留下一条
    /// `running` 请求行，由 deadline 回收器收敛
    async fn create_model_request_with_attempt(
        &self,
        request: NewModelRequest,
        attempt: AttemptRecord,
    ) -> Result<(), StoreError> {
        self.create_model_request(request).await?;
        self.record_attempt(attempt).await
    }
    async fn mark_send_state(
        &self,
        request_id: &ModelRequestId,
        state: UpstreamSendState,
    ) -> Result<(), StoreError>;
    async fn mark_downstream_committed(
        &self,
        request_id: &ModelRequestId,
        committed_at: SystemTime,
        client_status_code: Option<u16>,
    ) -> Result<(), StoreError>;
    async fn record_client_status(
        &self,
        request_id: &ModelRequestId,
        client_status_code: u16,
    ) -> Result<(), StoreError>;
    async fn record_intermediate_failure(
        &self,
        failure: IntermediateFailure,
    ) -> Result<(), StoreError>;
    /// 记录路由或准入拒绝；可恢复观测失败不改变客户端结果
    async fn record_entry_rejection(&self, _rejection: EntryRejection) -> Result<(), StoreError> {
        Ok(())
    }

    /// 记录不挂在 `model_requests` 上的账号探测失败；默认丢弃
    async fn record_probe_failure(&self, _failure: ProbeFailure) -> Result<(), StoreError> {
        Ok(())
    }
    async fn finalize_model_request(
        &self,
        finalization: ModelRequestFinalization,
    ) -> Result<(), StoreError>;

    async fn recover_expired(&self, now: SystemTime) -> Result<RecoveryReport, StoreError>;
}

/// 首事件能否交付客户端的持久化屏障
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitRequirement {
    CommitBeforeDelivery,
    AlreadyCommitted,
}

#[derive(Debug)]
pub struct CoordinatedEvent {
    events: Vec<ProviderEvent>,
    commit_requirement: CommitRequirement,
}

impl CoordinatedEvent {
    #[must_use]
    pub fn single(event: ProviderEvent, commit_requirement: CommitRequirement) -> Self {
        Self {
            events: vec![event],
            commit_requirement,
        }
    }

    /// 将一批 provider 事件合并为单个提交单元；空批次是无效投递状态
    pub fn try_batch(
        events: Vec<ProviderEvent>,
        commit_requirement: CommitRequirement,
    ) -> Result<Self, EngineError> {
        if events.is_empty() {
            return Err(EngineError::InvalidDeliveryState);
        }
        Ok(Self {
            events,
            commit_requirement,
        })
    }

    #[must_use]
    pub const fn commit_requirement(&self) -> CommitRequirement {
        self.commit_requirement
    }

    #[must_use]
    pub fn into_provider_events(self) -> Vec<ProviderEvent> {
        self.events
    }

    /// 返回本批次中 Provider 交付的私有会话更新
    #[must_use]
    pub fn session_update(&self) -> Option<&ProviderSessionState> {
        self.events.iter().find_map(ProviderEvent::session_update)
    }
}

/// 仅在当前请求实际选中对应平台时生效
struct ProviderDenial {
    provider: ProviderKind,
    error: GatewayError,
}

#[derive(Debug, Error)]
pub enum EngineError {
    #[error("client access denied for the selected provider")]
    ClientAccess(GatewayError),
    #[error("execution store failed")]
    Store(#[from] StoreError),
    #[error("provider `{provider}` is not registered")]
    ProviderNotRegistered { provider: String },
    #[error("provider metadata did not match the selected Provider and account")]
    ProviderMetadataMismatch,
    #[error("native continuation pin did not match the selected account")]
    ContinuationPinMismatch,
    #[error("provider did not use the account required by this execution")]
    RequiredAccountMismatch,
    #[error("provider selected an account outside the frozen client scope")]
    AccountOutsideClientScope,
    #[error("provider execution failed")]
    Provider(ProviderError),
    #[error("request was cancelled")]
    Cancelled,
    #[error("request deadline elapsed")]
    Deadline,
    #[error("routing plan has no candidate")]
    EmptyRoutingPlan,
    #[error("no provider attempt is active")]
    NoActiveAttempt,
    #[error("downstream delivery must be committed before execution can continue")]
    DownstreamCommitRequired,
    #[error("downstream delivery cannot be committed in the current state")]
    InvalidDeliveryState,
}

/// Engine 只组合 Store 与 Provider Registry；重试算法完全位于 coordinator
pub struct GatewayEngine<S: ?Sized> {
    store: Arc<S>,
    journal: Option<Arc<dyn budget::ClientChargeJournal>>,
    providers: provider::ProviderRegistry,
    client_retry: Option<Arc<dyn client_retry::ClientRetryStore>>,
    account_error_protection: Option<Arc<dyn crate::provider_ports::ProviderCooldownPort>>,
}

impl<S: ?Sized> GatewayEngine<S> {
    #[must_use]
    pub const fn new(store: Arc<S>, providers: provider::ProviderRegistry) -> Self {
        Self {
            store,
            journal: None,
            providers,
            client_retry: None,
            account_error_protection: None,
        }
    }

    #[must_use]
    pub fn with_account_error_protection(
        mut self,
        store: Arc<dyn crate::provider_ports::ProviderCooldownPort>,
    ) -> Self {
        self.account_error_protection = Some(store);
        self
    }

    #[must_use]
    pub fn with_client_retry_store(
        mut self,
        store: Arc<dyn client_retry::ClientRetryStore>,
    ) -> Self {
        self.client_retry = Some(store);
        self
    }

    #[must_use]
    pub const fn store(&self) -> &Arc<S> {
        &self.store
    }

    #[must_use]
    pub const fn providers(&self) -> &provider::ProviderRegistry {
        &self.providers
    }
}

fn admission_unavailable(source: budget::ClientBudgetError) -> ProviderError {
    ProviderError::new(
        ProviderErrorKind::ProviderInfrastructureUnavailable,
        UpstreamSendState::NotSent,
    )
    .with_source(source)
    .with_retry_prohibited()
}
