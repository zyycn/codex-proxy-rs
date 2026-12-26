//! Grok 会话选择、亲和键、账号租约与凭据失败反馈的传输合同

use std::collections::BTreeSet;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use gateway_core::account::{
    AccountCapacitySnapshot, AccountEligibilityPolicy, AccountRelation, AccountSelectionPolicy,
    CredentialRevision, ProviderAccountId,
};
use gateway_core::engine::policy::RequestPolicyContext;
use gateway_core::policy::ClientApiKeyId;
use gateway_core::routing::{FrozenAccountScope, UpstreamModelId};

use crate::SecretValue;

/// 注入的推理 transport 可识别的不透明假名化 egress/session 键
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct GrokSessionBinding(
    String,
    Option<gateway_core::account::OutboundProxy>,
    Option<(url::Url, CredentialRevision)>,
);

impl GrokSessionBinding {
    /// 创建有界的非敏感绑定引用
    ///
    /// # Errors
    ///
    /// 值为空、超长、含控制字符或使用保留前缀时返回错误
    pub fn new(value: impl Into<String>) -> Result<Self, GrokSessionDataError> {
        let value = value.into();
        if value.is_empty()
            || value.len() > 128
            || value.starts_with("__")
            || value.chars().any(char::is_control)
        {
            return Err(GrokSessionDataError::InvalidBinding);
        }
        Ok(Self(value, None, None))
    }

    /// 返回假名化的 transport 查找键
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    #[must_use]
    pub fn with_outbound_proxy(
        mut self,
        proxy: Option<gateway_core::account::OutboundProxy>,
    ) -> Self {
        self.1 = proxy;
        self
    }

    pub(crate) fn with_api_base_url(
        mut self,
        base_url: url::Url,
        revision: CredentialRevision,
    ) -> Self {
        self.2 = Some((base_url, revision));
        self
    }

    pub(crate) fn api_base_url(&self) -> Option<&url::Url> {
        self.2.as_ref().map(|(base_url, _)| base_url)
    }

    pub(crate) fn outbound_proxy(&self) -> Option<&gateway_core::account::OutboundProxy> {
        self.1.as_ref()
    }
}

impl fmt::Debug for GrokSessionBinding {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("GrokSessionBinding([PSEUDONYM])")
    }
}

/// 下游租户与会话标识或对话开头共同派生的账号亲和键
#[derive(Clone, PartialEq, Eq)]
pub struct GrokSessionAffinityKey {
    digest: [u8; 32],
    explicit: bool,
}

impl GrokSessionAffinityKey {
    pub(super) const fn from_session(digest: [u8; 32]) -> Self {
        Self {
            digest,
            explicit: true,
        }
    }

    pub(super) const fn from_content(digest: [u8; 32]) -> Self {
        Self {
            digest,
            explicit: false,
        }
    }

    pub(crate) const fn is_explicit(&self) -> bool {
        self.explicit
    }

    pub(crate) fn store_key(
        &self,
    ) -> Result<
        gateway_core::provider_ports::ProviderSessionAffinityKey,
        gateway_core::provider_ports::ProviderStoreError,
    > {
        gateway_core::provider_ports::ProviderSessionAffinityKey::try_new(
            self.digest
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>(),
        )
    }
}

impl fmt::Debug for GrokSessionAffinityKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("GrokSessionAffinityKey([PSEUDONYM])")
    }
}

/// 由 selector 持有的凭据、容量与 egress 亲和守卫
pub trait GrokSessionLeaseGuard: Send + Sync + 'static {}

impl<T> GrokSessionLeaseGuard for T where T: Send + Sync + 'static {}

/// 一个选中的上游会话及其持有的活跃 lease
pub struct SelectedGrokSession {
    account_snapshot: Option<gateway_core::account::AccountHistorySnapshot>,
    account_id: ProviderAccountId,
    credential_revision: CredentialRevision,
    access_token: SecretValue,
    user_id: Option<SecretValue>,
    email: Option<SecretValue>,
    binding: GrokSessionBinding,
    pub(crate) affinity_relation: AccountRelation,
    allows_account_state_mutation: bool,
    capacity: Option<AccountCapacitySnapshot>,
    _guard: Box<dyn GrokSessionLeaseGuard>,
}

impl SelectedGrokSession {
    /// 从 Provider 持有的明文 OAuth 材料构造选中会话
    ///
    /// # Errors
    ///
    /// 快照缺少凭据，或 auth/header 值格式非法时返回错误
    pub fn new(
        account_id: ProviderAccountId,
        credential_revision: CredentialRevision,
        access_token: SecretValue,
        user_id: SecretValue,
        email: Option<SecretValue>,
        binding: GrokSessionBinding,
        guard: impl GrokSessionLeaseGuard,
    ) -> Result<Self, GrokSessionDataError> {
        if !valid_secret_header(&access_token, 64 * 1024)
            || !valid_secret_header(&user_id, 1_024)
            || email
                .as_ref()
                .is_some_and(|value| !valid_secret_header(value, 1_024))
        {
            return Err(GrokSessionDataError::InvalidSecretValue);
        }
        Ok(Self {
            account_snapshot: None,
            account_id,
            credential_revision,
            access_token,
            user_id: Some(user_id),
            email,
            binding,
            affinity_relation: AccountRelation::Unknown,
            allows_account_state_mutation: true,
            capacity: None,
            _guard: Box::new(guard),
        })
    }

    pub(crate) fn api_key(
        account_id: ProviderAccountId,
        credential_revision: CredentialRevision,
        api_key: SecretValue,
        binding: GrokSessionBinding,
    ) -> Result<Self, GrokSessionDataError> {
        if !valid_secret_header(&api_key, 16 * 1024) || binding.api_base_url().is_none() {
            return Err(GrokSessionDataError::InvalidSecretValue);
        }
        Ok(Self {
            account_snapshot: None,
            account_id,
            credential_revision,
            access_token: api_key,
            user_id: None,
            email: None,
            binding,
            affinity_relation: AccountRelation::Unknown,
            allows_account_state_mutation: true,
            capacity: None,
            _guard: Box::new(()),
        })
    }

    pub(crate) fn is_api_key(&self) -> bool {
        self.binding.api_base_url().is_some()
    }

    /// 凭据验证与会话认领完成后才转交租约，冲突时选择器仍可显式释放
    pub(crate) fn with_lease_guard(mut self, guard: impl GrokSessionLeaseGuard) -> Self {
        self._guard = Box::new(guard);
        self
    }

    /// 标记禁用账号的管理端诊断只读取真实上游结果，不回写账号状态
    #[must_use]
    pub(crate) const fn without_account_state_mutation(mut self) -> Self {
        self.allows_account_state_mutation = false;
        self
    }

    #[must_use]
    pub(crate) const fn with_capacity_snapshot(
        mut self,
        capacity: Option<AccountCapacitySnapshot>,
    ) -> Self {
        self.capacity = capacity;
        self
    }

    #[must_use]
    pub(crate) fn with_account_snapshot(
        mut self,
        snapshot: gateway_core::account::AccountHistorySnapshot,
    ) -> Self {
        self.account_snapshot = Some(snapshot);
        self
    }

    #[must_use]
    pub const fn account_snapshot(&self) -> Option<&gateway_core::account::AccountHistorySnapshot> {
        self.account_snapshot.as_ref()
    }

    /// 返回选中的账号 ID
    #[must_use]
    pub const fn account_id(&self) -> &ProviderAccountId {
        &self.account_id
    }

    /// 返回 selector 冻结的凭据 revision
    #[must_use]
    pub const fn credential_revision(&self) -> CredentialRevision {
        self.credential_revision
    }

    /// 返回用于显式构造 Bearer header 的凭据
    #[must_use]
    pub const fn access_token(&self) -> &SecretValue {
        &self.access_token
    }

    /// 返回 OAuth 官方代理使用的已验证 user ID
    #[must_use]
    pub const fn user_id(&self) -> Option<&SecretValue> {
        self.user_id.as_ref()
    }

    /// 返回用于官方代理 header 的可选已验证 email
    #[must_use]
    pub const fn email(&self) -> Option<&SecretValue> {
        self.email.as_ref()
    }

    /// 返回假名化的 egress/session transport 绑定
    #[must_use]
    pub const fn binding(&self) -> &GrokSessionBinding {
        &self.binding
    }

    #[must_use]
    pub(crate) const fn allows_account_state_mutation(&self) -> bool {
        self.allows_account_state_mutation
    }

    #[must_use]
    pub(crate) const fn capacity_snapshot(&self) -> Option<AccountCapacitySnapshot> {
        self.capacity
    }
}

impl fmt::Debug for SelectedGrokSession {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SelectedGrokSession")
            .field("account_id", &self.account_id)
            .field("credential_revision", &self.credential_revision)
            .field("access_token", &"[REDACTED]")
            .field("user_id", &"[REDACTED]")
            .field("email", &self.email.as_ref().map(|_| "[REDACTED]"))
            .field("binding", &self.binding)
            .field(
                "allows_account_state_mutation",
                &self.allows_account_state_mutation,
            )
            .field("guard", &"[LEASE]")
            .finish()
    }
}

/// 单次 selector 调用的入参，持有冻结且不含密钥的尝试视图
#[derive(Debug, Clone)]
pub struct GrokSessionSelection {
    pub(crate) continuation_owner: Option<ProviderAccountId>,
    pub(crate) upstream_context: Option<gateway_core::engine::AttemptContext>,
    pub(crate) adapter_required: bool,
    pub(crate) lease_metadata: Option<Arc<gateway_core::provider_ports::ProviderLeaseMetadata>>,
    upstream_model: UpstreamModelId,
    excluded_accounts: BTreeSet<ProviderAccountId>,
    required_account: Option<ProviderAccountId>,
    account_selection_policy: AccountSelectionPolicy,
    eligibility: AccountEligibilityPolicy,
    affinity: Option<GrokSessionAffinityKey>,
    deadline: gateway_core::lifecycle::Deadline,
    cancellation: gateway_core::lifecycle::CancellationToken,
    account_scope: Arc<FrozenAccountScope>,
    client_api_key_id: ClientApiKeyId,
    concurrency_wait_budget: gateway_core::concurrency::ConcurrencyWaitBudget,
    request_policy: Option<RequestPolicyContext>,
    attempt_index: std::num::NonZeroU32,
}

impl GrokSessionSelection {
    pub(crate) fn with_lease_metadata(
        mut self,
        metadata: Option<Arc<gateway_core::provider_ports::ProviderLeaseMetadata>>,
    ) -> Self {
        self.lease_metadata = metadata;
        self
    }

    pub(crate) fn with_cancellation(
        mut self,
        cancellation: gateway_core::lifecycle::CancellationToken,
    ) -> Self {
        self.cancellation = cancellation;
        self
    }

    pub(crate) fn cancellation(&self) -> &gateway_core::lifecycle::CancellationToken {
        &self.cancellation
    }

    /// 创建不可变的选择请求
    #[must_use]
    pub fn new(
        upstream_model: UpstreamModelId,
        excluded_accounts: BTreeSet<ProviderAccountId>,
        required_account: Option<ProviderAccountId>,
        account_selection_policy: AccountSelectionPolicy,
        deadline: impl Into<gateway_core::lifecycle::Deadline>,
        account_scope: Arc<FrozenAccountScope>,
        client_api_key_id: ClientApiKeyId,
    ) -> Self {
        Self {
            lease_metadata: None,
            continuation_owner: None,
            upstream_context: None,
            adapter_required: false,
            upstream_model,
            excluded_accounts,
            required_account,
            account_selection_policy,
            eligibility: AccountEligibilityPolicy::Enforce,
            affinity: None,
            deadline: deadline.into(),
            cancellation: gateway_core::lifecycle::CancellationToken::new(),
            account_scope,
            client_api_key_id,
            concurrency_wait_budget: gateway_core::concurrency::ConcurrencyWaitBudget::default(),
            request_policy: None,
            attempt_index: std::num::NonZeroU32::MIN,
        }
    }

    /// 附着普通数据面请求冻结的插件策略；管理诊断保持空值
    #[must_use]
    pub(crate) fn with_request_policy(
        mut self,
        policy: Option<RequestPolicyContext>,
        attempt_index: std::num::NonZeroU32,
    ) -> Self {
        self.request_policy = policy;
        self.attempt_index = attempt_index;
        self
    }

    /// 保留账号亲和键的来源，供选号时区分显式会话和对话开头
    #[must_use]
    pub fn with_affinity(mut self, affinity: Option<GrokSessionAffinityKey>) -> Self {
        self.affinity = affinity;
        self
    }

    /// 延续 Core 的请求级排队预算
    #[must_use]
    pub(crate) fn with_concurrency_wait_budget(
        mut self,
        budget: gateway_core::concurrency::ConcurrencyWaitBudget,
    ) -> Self {
        self.concurrency_wait_budget = budget;
        self
    }

    pub(crate) const fn concurrency_wait_budget(
        &self,
    ) -> &gateway_core::concurrency::ConcurrencyWaitBudget {
        &self.concurrency_wait_budget
    }

    /// 为固定账号的管理端诊断指定本地可用性判定策略
    #[must_use]
    pub(crate) const fn with_eligibility_policy(
        mut self,
        eligibility: AccountEligibilityPolicy,
    ) -> Self {
        self.eligibility = eligibility;
        self
    }

    /// 返回冻结的上游模型
    #[must_use]
    pub const fn upstream_model(&self) -> &UpstreamModelId {
        &self.upstream_model
    }

    /// 返回协调方已尝试过的账号
    #[must_use]
    pub const fn excluded_accounts(&self) -> &BTreeSet<ProviderAccountId> {
        &self.excluded_accounts
    }

    /// 返回 Core 约束下本次调用唯一允许的账号
    #[must_use]
    pub const fn required_account(&self) -> Option<&ProviderAccountId> {
        self.required_account.as_ref()
    }

    /// 返回冻结的全局账号调度策略
    #[must_use]
    pub const fn account_selection_policy(&self) -> AccountSelectionPolicy {
        self.account_selection_policy
    }

    #[must_use]
    pub const fn eligibility(&self) -> AccountEligibilityPolicy {
        self.eligibility
    }

    /// 返回不含原始客户端会话值的账号亲和键
    #[must_use]
    pub const fn affinity(&self) -> Option<&GrokSessionAffinityKey> {
        self.affinity.as_ref()
    }

    /// 返回限定调度租约的绝对截止时间
    #[must_use]
    pub const fn deadline(&self) -> gateway_core::lifecycle::Deadline {
        self.deadline
    }

    #[must_use]
    pub const fn account_scope(&self) -> &Arc<FrozenAccountScope> {
        &self.account_scope
    }

    #[must_use]
    pub const fn client_api_key_id(&self) -> &ClientApiKeyId {
        &self.client_api_key_id
    }

    #[must_use]
    pub(crate) const fn request_policy(&self) -> Option<&RequestPolicyContext> {
        self.request_policy.as_ref()
    }

    #[must_use]
    pub(crate) const fn attempt_index(&self) -> std::num::NonZeroU32 {
        self.attempt_index
    }
}

/// Grok session selector 返回的 future
pub type GrokSessionSelectorFuture<'a> = Pin<
    Box<dyn Future<Output = Result<SelectedGrokSession, GrokSessionSelectorError>> + Send + 'a>,
>;

/// 已脱敏的上游失败反馈；selector 决定账号持久状态或细粒度运行时 cooldown
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrokCredentialFailure {
    /// 选中的 OAuth token 被拒绝
    Unauthorized,
    /// 选中的 OAuth 账号被限流
    RateLimited {
        /// 已解析并脱敏的延迟；不保留上游原始 header
        retry_after: Option<Duration>,
    },
    /// 选中的 OAuth 账号付费额度耗尽
    QuotaExhausted,
    /// 选中的 OAuth 账号订阅级免费额度耗尽
    FreeQuotaExhausted,
    /// HTTP 402 没有给出可证明账号额度耗尽的稳定信号
    PaymentRequired {
        /// 已解析并脱敏的延迟；缺失时由 selector 使用短暂默认值
        retry_after: Option<Duration>,
    },
    /// 指定模型的免费用量耗尽，只冷却该账号上的目标模型
    ModelQuotaExhausted {
        upstream_model: UpstreamModelId,
        retry_after: Option<Duration>,
    },
    /// 选中账号只缺少指定模型的访问权限
    ModelAccessDenied {
        upstream_model: UpstreamModelId,
        retry_after: Option<Duration>,
    },
    /// 非内容策略的 403：当前账号的访问资格暂不可用
    AccessDenied,
    /// 上游明确报告模型容量不足；重模型按模型隔离，其余账号短暂冷却
    ModelCapacity { upstream_model: UpstreamModelId },
    /// 上游返回空模型输出
    EmptyUpstream,
    /// 上游 5xx/529 暂时不可用
    UpstreamUnavailable,
    /// 成功的 SSE 响应在终止 Responses 事件前结束
    StreamInterrupted,
}

/// 一次 best-effort 凭据反馈写入返回的 future
pub type GrokCredentialFeedbackFuture<'a> = Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

/// 运行时端口：选出恰好一个可用 OAuth 会话，并获取流生命周期所需的全部
/// 凭据、容量与出口租约
pub trait GrokSessionSelector: Send + Sync {
    /// 执行一次选择，不做 Provider 内部回退
    fn select(&self, request: GrokSessionSelection) -> GrokSessionSelectorFuture<'_>;

    /// 记录一条已分类的失败反馈，不重试也不替换原错误
    fn record_failure<'a>(
        &'a self,
        session: &'a SelectedGrokSession,
        failure: GrokCredentialFailure,
    ) -> GrokCredentialFeedbackFuture<'a>;

    /// 成功完成真实上游请求后收敛账号的可恢复状态
    ///
    /// 默认实现让只关心选择或失败反馈的测试替身无需模拟持久状态写入
    fn record_success<'a>(
        &'a self,
        _: &'a SelectedGrokSession,
    ) -> GrokCredentialFeedbackFuture<'a> {
        Box::pin(async {})
    }
}

/// 不含密钥的选择器失败
#[derive(Debug, thiserror::Error)]
pub enum GrokSessionSelectorError {
    #[error("request authorization revision could not be confirmed")]
    AdmissionUnavailable(#[source] gateway_core::error::ErrorSource),
    #[error(transparent)]
    QueueRejected(#[from] gateway_core::concurrency::QueueRejection),
    /// 没有会话同时满足模型、状态与排除约束
    #[error("no eligible Grok Build session is available")]
    NoEligibleSession,
    #[error("native continuation owner is off duty")]
    OffDutyContinuation,
    #[error("the original session account is unavailable and migration is disabled")]
    SessionMigrationBlocked,
    /// 所有可用会话当前均被租出或处于限速间隔
    #[error("Grok Build session capacity is unavailable")]
    CapacityUnavailable {
        /// 选择器推导出的可选延迟
        retry_after: Option<Duration>,
    },
    /// 每个可用会话都处于运行时冷却窗口内
    #[error("Grok Build account is cooling down")]
    AccountCoolingDown {
        /// 最早恢复的会话剩余冷却时长
        retry_after: Option<Duration>,
    },
    /// 每个可用会话都只针对当前模型处于运行时冷却窗口内
    #[error("Grok Build model is cooling down for the available accounts")]
    ModelCoolingDown {
        /// 最早恢复的账号+模型组合剩余冷却时长
        retry_after: Option<Duration>,
    },
    /// 会话元数据或 Provider 持有的明文密钥非法
    #[error("Grok Build session data is invalid")]
    InvalidSession(#[source] Option<gateway_core::error::ErrorSource>),
    /// 选择器依赖的后端服务不可用
    #[error("Grok Build session selector is unavailable")]
    Unavailable(#[source] Option<gateway_core::error::ErrorSource>),
    /// 插件调度策略明确拒绝本次请求
    #[error("account scheduling policy rejected the request")]
    PolicyRejected,
    /// 插件排除了本轮全部候选，终止本次调度
    #[error("account scheduling policy left no selectable account")]
    PolicyFiltered,
    /// 插件调度策略调用失败且配置为拒绝
    #[error("account scheduling policy is unavailable")]
    PolicyUnavailable,
}

/// 构造选中会话时的失败
#[derive(Debug, thiserror::Error, Clone, Copy, PartialEq, Eq)]
pub enum GrokSessionDataError {
    /// access token 或已验证身份头格式非法
    #[error("selected session contains an invalid secret value")]
    InvalidSecretValue,
    /// 出口/会话绑定非法
    #[error("selected session binding is invalid")]
    InvalidBinding,
}

fn valid_secret_header(value: &SecretValue, max_bytes: usize) -> bool {
    !value.is_empty()
        && value.len() <= max_bytes
        && value
            .expose()
            .bytes()
            .all(|byte| (0x20..=0x7e).contains(&byte))
}
