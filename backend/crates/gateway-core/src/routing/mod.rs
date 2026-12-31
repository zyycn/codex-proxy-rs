//! Provider、模型目录、精确模型映射与请求级候选计划

mod catalog;
pub mod extensions;
pub mod request_settings;
pub mod snapshot;

pub use crate::account::scope::{
    AccountGroupId, AccountRoutingScopeKind, AccountRoutingSnapshot, ClientRoutingScope,
    FrozenAccountScope, RoutingGroupSnapshot, RuntimeAccount, RuntimeAccountDirectory,
};
pub use crate::identity::ProviderKind;
pub use catalog::{
    AccountModelMetadata, AgentModelListing, ContributedModel, ContributedModelAlias,
    ContributedProvider, ExecutableModelMetadata, ModelMetadataSource, ProviderCatalogGeneration,
    ProviderCatalogPort, ProviderCatalogUnavailable, ProviderModelCapabilities,
    ProviderModelContent, ProviderModelDescriptor, PublicModelDescriptor, ReasoningModelVariant,
};
pub use snapshot::RuntimeSnapshot;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::num::{NonZeroU32, NonZeroU64};
use std::sync::Arc;

use crate::account::AccountSelectionPolicy;
use crate::operation::{CapabilityRequirements, Feature, OperationKind};
use crate::validation::{IdentifierError, RoutingError, validate_text};

/// 客户端请求中的模型名称
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize)]
#[serde(transparent)]
pub struct PublicModelId(String);

impl<'de> serde::Deserialize<'de> for PublicModelId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::new(<String as serde::Deserialize>::deserialize(deserializer)?)
            .map_err(serde::de::Error::custom)
    }
}

impl PublicModelId {
    pub fn new(value: impl Into<String>) -> Result<Self, IdentifierError> {
        let value = value.into();
        validate_text(&value, 256, true, None)?;
        Ok(Self(value))
    }

    /// 从客户端 OpenAI wire 读取模型名
    ///
    /// 该值只作为路由查询键；具体模型字符串能否被上游接受由 Provider 决定，
    /// 因而不能把内部标识长度或控制字符规则当作入站 schema gate
    ///
    /// # Errors
    ///
    /// 空模型名无法参与路由时返回错误
    pub fn from_client_wire(value: impl Into<String>) -> Result<Self, IdentifierError> {
        let value = value.into();
        if value.is_empty() {
            return Err(IdentifierError::Empty);
        }
        Ok(Self(value))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// 已卸载平台的限定名同样保留，禁止作为内置平台未知型号透传
    #[must_use]
    pub fn is_plugin_qualified(&self) -> bool {
        Self::qualified(self.as_str())
    }

    fn qualified(name: &str) -> bool {
        ProviderKind::plugin_namespace(name) && name.contains('/')
    }
}

impl std::borrow::Borrow<str> for PublicModelId {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for PublicModelId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Provider 实际接收的模型名称
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize)]
#[serde(transparent)]
pub struct UpstreamModelId(String);

impl<'de> serde::Deserialize<'de> for UpstreamModelId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::new(<String as serde::Deserialize>::deserialize(deserializer)?)
            .map_err(serde::de::Error::custom)
    }
}

impl UpstreamModelId {
    pub fn new(value: impl Into<String>) -> Result<Self, IdentifierError> {
        let value = value.into();
        validate_text(&value, 256, true, None)?;
        Ok(Self(value))
    }

    /// 从未命中显式映射的客户端模型名构造同名上游模型
    ///
    /// 目录和配置仍使用 [`Self::new`] 的内部标识约束；客户端 wire 只要求非空，
    /// 具体模型字符串是否可用由绑定 Provider 决定
    pub fn from_client_wire(value: impl Into<String>) -> Result<Self, IdentifierError> {
        let value = value.into();
        if value.is_empty() {
            return Err(IdentifierError::Empty);
        }
        Ok(Self(value))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for UpstreamModelId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::borrow::Borrow<str> for UpstreamModelId {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

/// `runtime_settings.config_revision`
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ConfigRevision(NonZeroU64);

impl ConfigRevision {
    pub fn new(value: u64) -> Result<Self, RoutingError> {
        NonZeroU64::new(value)
            .map(Self)
            .ok_or(RoutingError::InvalidRevision)
    }

    #[must_use]
    pub const fn get(self) -> u64 {
        self.0.get()
    }
}

/// Provider 实时目录报告的能力支持等级
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SupportLevel {
    Native,
    Emulated,
    Unsupported,
    Unknown,
}

/// Provider 实时模型目录中的能力事实；不落 PostgreSQL
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelCapabilities {
    operations: BTreeMap<OperationKind, Option<BTreeSet<crate::account::ProviderAccountId>>>,
    features: BTreeMap<Feature, SupportLevel>,
    max_output_tokens: Option<u64>,
    upstream_validates_features: bool,
    native_generation_protocols: BTreeSet<&'static str>,
    translated_generation_protocols: BTreeSet<&'static str>,
    reasoning_variants: BTreeMap<String, ReasoningModelVariant>,
    account_metadata: BTreeMap<crate::account::ProviderAccountId, AccountModelMetadata>,
    native_web_search_helper: Option<&'static str>,
    dedicated_web_search: Option<Arc<BTreeMap<crate::account::ProviderAccountId, UpstreamModelId>>>,
}

/// Provider 为客户端模型目录提供的展示与交互能力
///
/// 该值不参与路由，也不把任一 Provider 的 wire 类型带入 Core
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelPresentation {
    display_name: Option<String>,
    description: Option<String>,
    default_reasoning_effort: Option<String>,
    supported_reasoning_efforts: Vec<String>,
    reasoning_summary: bool,
    context_window_tokens: Option<u64>,
    max_context_window_tokens: Option<u64>,
    image_input: bool,
    agent_tools: bool,
    parallel_tool_calls: bool,
    search_tool: bool,
    image_detail_original: bool,
    verbosity: bool,
    service_tiers: Vec<ModelServiceTier>,
    hidden: bool,
}

/// Provider 声明给 Codex 客户端的服务档位
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelServiceTier {
    id: String,
    name: String,
    description: String,
    speed_tier: Option<String>,
}

impl ModelServiceTier {
    #[must_use]
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        description: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            description: description.into(),
            speed_tier: None,
        }
    }

    #[must_use]
    pub fn with_speed_tier(mut self, speed_tier: impl Into<String>) -> Self {
        self.speed_tier = Some(speed_tier.into());
        self
    }

    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub fn description(&self) -> &str {
        &self.description
    }

    #[must_use]
    pub fn speed_tier(&self) -> Option<&str> {
        self.speed_tier.as_deref()
    }
}

impl ModelPresentation {
    #[must_use]
    pub fn new(display_name: Option<String>, description: Option<String>) -> Self {
        Self {
            display_name,
            description,
            ..Self::default()
        }
    }

    #[must_use]
    pub fn with_reasoning(
        mut self,
        default_effort: Option<String>,
        supported_efforts: Vec<String>,
    ) -> Self {
        self.default_reasoning_effort = default_effort;
        self.supported_reasoning_efforts = supported_efforts;
        self
    }

    #[must_use]
    pub const fn with_context_window_tokens(mut self, context_window_tokens: Option<u64>) -> Self {
        self.context_window_tokens = context_window_tokens;
        self
    }

    #[must_use]
    pub const fn with_reasoning_summary(mut self, reasoning_summary: bool) -> Self {
        self.reasoning_summary = reasoning_summary;
        self
    }

    /// 目录声明的可覆盖上限；客户端本地 context window 覆盖会被它钳制
    #[must_use]
    pub const fn with_max_context_window_tokens(
        mut self,
        max_context_window_tokens: Option<u64>,
    ) -> Self {
        self.max_context_window_tokens = max_context_window_tokens;
        self
    }

    #[must_use]
    pub const fn with_image_input(mut self, image_input: bool) -> Self {
        self.image_input = image_input;
        self
    }

    #[must_use]
    pub const fn with_agent_tools(mut self, agent_tools: bool, parallel_tool_calls: bool) -> Self {
        self.agent_tools = agent_tools;
        self.parallel_tool_calls = parallel_tool_calls;
        self
    }

    #[must_use]
    pub const fn with_search_tool(mut self, search_tool: bool) -> Self {
        self.search_tool = search_tool;
        self
    }

    #[must_use]
    pub const fn with_image_detail_original(mut self, image_detail_original: bool) -> Self {
        self.image_detail_original = image_detail_original;
        self
    }

    #[must_use]
    pub const fn with_verbosity(mut self, verbosity: bool) -> Self {
        self.verbosity = verbosity;
        self
    }

    #[must_use]
    pub fn with_service_tiers(mut self, service_tiers: Vec<ModelServiceTier>) -> Self {
        self.service_tiers = service_tiers;
        self
    }

    #[must_use]
    pub const fn with_hidden(mut self, hidden: bool) -> Self {
        self.hidden = hidden;
        self
    }

    #[must_use]
    pub fn display_name(&self) -> Option<&str> {
        self.display_name.as_deref()
    }

    #[must_use]
    pub fn description(&self) -> Option<&str> {
        self.description.as_deref()
    }

    #[must_use]
    pub fn default_reasoning_effort(&self) -> Option<&str> {
        self.default_reasoning_effort.as_deref()
    }

    #[must_use]
    pub fn supported_reasoning_efforts(&self) -> &[String] {
        &self.supported_reasoning_efforts
    }

    #[must_use]
    pub const fn reasoning_summary(&self) -> bool {
        self.reasoning_summary
    }

    #[must_use]
    pub const fn context_window_tokens(&self) -> Option<u64> {
        self.context_window_tokens
    }

    #[must_use]
    pub const fn max_context_window_tokens(&self) -> Option<u64> {
        self.max_context_window_tokens
    }

    #[must_use]
    pub const fn image_input(&self) -> bool {
        self.image_input
    }

    #[must_use]
    pub const fn agent_tools(&self) -> bool {
        self.agent_tools
    }

    #[must_use]
    pub const fn parallel_tool_calls(&self) -> bool {
        self.parallel_tool_calls
    }

    #[must_use]
    pub const fn search_tool(&self) -> bool {
        self.search_tool
    }

    #[must_use]
    pub const fn image_detail_original(&self) -> bool {
        self.image_detail_original
    }

    #[must_use]
    pub const fn verbosity(&self) -> bool {
        self.verbosity
    }

    #[must_use]
    pub fn service_tiers(&self) -> &[ModelServiceTier] {
        &self.service_tiers
    }

    #[must_use]
    pub const fn hidden(&self) -> bool {
        self.hidden
    }
}

/// 一个公开模型及其 Provider 编译后的客户端画像
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicModelProfile {
    model: PublicModelId,
    presentation: ModelPresentation,
}

impl PublicModelProfile {
    #[must_use]
    pub const fn new(model: PublicModelId, presentation: ModelPresentation) -> Self {
        Self {
            model,
            presentation,
        }
    }

    #[must_use]
    pub const fn model(&self) -> &PublicModelId {
        &self.model
    }

    #[must_use]
    pub const fn presentation(&self) -> &ModelPresentation {
        &self.presentation
    }
}

impl ModelCapabilities {
    #[must_use]
    pub fn new(operations: BTreeSet<OperationKind>, max_output_tokens: Option<u64>) -> Self {
        Self::from_operations(
            operations.into_iter().map(|kind| (kind, None)).collect(),
            max_output_tokens,
        )
    }

    /// 按账号声明各操作的支持范围，未声明该操作的账号不贡献原生能力
    #[must_use]
    pub fn from_operation_accounts(
        accounts: BTreeMap<OperationKind, BTreeSet<crate::account::ProviderAccountId>>,
        max_output_tokens: Option<u64>,
    ) -> Self {
        Self::from_operations(
            accounts
                .into_iter()
                .filter(|(_, accounts)| !accounts.is_empty())
                .map(|(kind, accounts)| (kind, Some(accounts)))
                .collect(),
            max_output_tokens,
        )
    }

    fn from_operations(
        operations: BTreeMap<OperationKind, Option<BTreeSet<crate::account::ProviderAccountId>>>,
        max_output_tokens: Option<u64>,
    ) -> Self {
        Self {
            operations,
            features: BTreeMap::new(),
            max_output_tokens,
            upstream_validates_features: false,
            native_generation_protocols: BTreeSet::new(),
            translated_generation_protocols: BTreeSet::new(),
            reasoning_variants: BTreeMap::new(),
            account_metadata: BTreeMap::new(),
            dedicated_web_search: None,
            native_web_search_helper: None,
        }
    }

    #[must_use]
    pub fn with_feature(mut self, feature: Feature, support: SupportLevel) -> Self {
        self.features.insert(feature, support);
        self
    }

    /// 分组名只按请求明确声明的档位解析，不推测默认型号
    #[must_use]
    pub fn with_reasoning_variants(
        mut self,
        variants: BTreeMap<String, ReasoningModelVariant>,
    ) -> Self {
        self.reasoning_variants = variants;
        self
    }

    #[must_use]
    pub fn reasoning_variants(&self) -> &BTreeMap<String, ReasoningModelVariant> {
        &self.reasoning_variants
    }

    #[must_use]
    pub fn with_account_metadata(
        mut self,
        metadata: BTreeMap<crate::account::ProviderAccountId, AccountModelMetadata>,
    ) -> Self {
        self.account_metadata = metadata;
        self
    }

    /// 声明托管搜索必须独立选型，空目录表示目前没有搜索目标
    #[must_use]
    pub fn with_dedicated_web_search(
        mut self,
        targets: BTreeMap<crate::account::ProviderAccountId, UpstreamModelId>,
    ) -> Self {
        self.dedicated_web_search = Some(Arc::new(targets));
        self
    }

    /// 原生客户端用固定辅助型号发起独立搜索，目标来自 Provider 的账号搜索目录
    #[must_use]
    pub fn with_native_web_search_helper(
        mut self,
        model: &'static str,
        targets: BTreeMap<crate::account::ProviderAccountId, UpstreamModelId>,
    ) -> Self {
        self.native_web_search_helper = Some(model);
        self.with_dedicated_web_search(targets)
    }

    /// 将请求形态 feature 的最终合法性判断交给上游 wire API
    #[must_use]
    pub const fn with_upstream_feature_validation(mut self) -> Self {
        self.upstream_validates_features = true;
        self
    }

    /// 声明原生生成协议；额外转换入口须显式登记，其他操作沿用各自的能力约束
    #[must_use]
    pub fn with_generation_protocol(mut self, protocol: &'static str) -> Self {
        self.native_generation_protocols = BTreeSet::from([protocol]);
        self
    }

    /// 同一 Provider 可包含不同协议的账号，最终资格仍由账号选择器核对
    #[must_use]
    pub fn with_native_generation_protocols(
        mut self,
        protocols: impl IntoIterator<Item = &'static str>,
    ) -> Self {
        self.native_generation_protocols = protocols.into_iter().collect();
        self
    }

    /// 声明 Provider 已实现的跨协议生成入口，不改变原生入口的资格
    #[must_use]
    pub fn with_translated_generation_protocols(
        mut self,
        protocols: impl IntoIterator<Item = &'static str>,
    ) -> Self {
        self.translated_generation_protocols = protocols.into_iter().collect();
        self
    }

    fn operation_accounts(
        &self,
        kind: OperationKind,
    ) -> Option<&BTreeSet<crate::account::ProviderAccountId>> {
        self.operations.get(&kind).and_then(Option::as_ref)
    }

    pub(crate) fn supports_generation_protocol(&self, protocol: &str) -> bool {
        self.operations.contains_key(&OperationKind::Generate)
            && (self.native_generation_protocols.is_empty()
                || self.native_generation_protocols.contains(protocol)
                || self.translated_generation_protocols.contains(protocol))
    }

    fn match_operation(
        &self,
        operation: &crate::operation::Operation,
        requirements: &CapabilityRequirements,
    ) -> Option<BTreeSet<Feature>> {
        if operation.requires_native_protocol()
            && !self
                .native_generation_protocols
                .contains(operation.protocol())
        {
            return None;
        }
        if matches!(operation, crate::operation::Operation::Generate(_))
            && !self.supports_generation_protocol(operation.protocol())
        {
            return None;
        }
        if matches!(operation, crate::operation::Operation::CountTokens(_))
            && operation.protocol() != "token-count"
            && !self.native_generation_protocols.is_empty()
            && !self
                .native_generation_protocols
                .contains(operation.protocol())
        {
            return None;
        }
        self.match_requirements(requirements)
    }

    #[must_use]
    pub fn match_requirements(
        &self,
        requirements: &CapabilityRequirements,
    ) -> Option<BTreeSet<Feature>> {
        if !self.operations.contains_key(&requirements.operation())
            || requirements
                .requested_output_tokens()
                .is_some_and(|requested| {
                    self.max_output_tokens
                        .is_some_and(|maximum| requested > maximum)
                })
        {
            return None;
        }

        // 其他能力可以交给上游验证，Daybreak 不能回退到未声明资格的平台
        if requirements.features().iter().any(|feature| {
            matches!(feature, Feature::Daybreak(_))
                && self.features.get(feature) != Some(&SupportLevel::Native)
        }) {
            return None;
        }
        if self.upstream_validates_features {
            return Some(BTreeSet::new());
        }

        let mut emulated = BTreeSet::new();
        for feature in requirements.features() {
            match self
                .features
                .get(feature)
                .copied()
                .unwrap_or(SupportLevel::Unknown)
            {
                SupportLevel::Native => {}
                SupportLevel::Emulated => {
                    emulated.insert(*feature);
                }
                SupportLevel::Unsupported | SupportLevel::Unknown => return None,
            }
        }
        Some(emulated)
    }
}

/// 一个 Provider 实时发现的上游模型能力
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderModel {
    provider: ProviderKind,
    upstream_model: UpstreamModelId,
    capabilities: ModelCapabilities,
    presentation: Option<ModelPresentation>,
}

impl ProviderModel {
    #[must_use]
    pub const fn new(
        provider: ProviderKind,
        upstream_model: UpstreamModelId,
        capabilities: ModelCapabilities,
    ) -> Self {
        Self {
            provider,
            upstream_model,
            capabilities,
            presentation: None,
        }
    }

    #[must_use]
    pub fn with_presentation(mut self, presentation: ModelPresentation) -> Self {
        self.presentation = Some(presentation);
        self
    }

    #[must_use]
    pub const fn provider(&self) -> &ProviderKind {
        &self.provider
    }

    #[must_use]
    pub const fn upstream_model(&self) -> &UpstreamModelId {
        &self.upstream_model
    }

    #[must_use]
    pub const fn presentation(&self) -> Option<&ModelPresentation> {
        self.presentation.as_ref()
    }
}

/// 本次请求选择 Provider 时使用的动态过滤事实
#[derive(Debug, Clone, Default)]
pub struct RoutingContext {
    /// 管理端 connection test 显式限制的 Provider；普通请求留空
    pub required_provider: Option<ProviderKind>,
    pub blocked_providers: BTreeSet<ProviderKind>,
}

/// 直连模型及首次原生续接必须使用的账号
pub struct DirectAccountModel<'a> {
    pub provider: &'a ProviderKind,
    pub model: &'a UpstreamModelId,
    pub continuation_owner: Option<&'a crate::account::ProviderAccountId>,
}

/// 已绑定 Provider 的请求候选；模型端点携带真实上游模型，原生端点不虚构模型
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderCandidate {
    dedicated_web_search: bool,
    provider: ProviderKind,
    requires_direct_authentication: bool,
    upstream_model: Option<UpstreamModelId>,
    emulated_features: BTreeSet<Feature>,
    account_scope: Arc<FrozenAccountScope>,
}

impl ProviderCandidate {
    /// 搜索目标和账号范围已经由目录解析，Provider 依此选择上游请求类型
    #[must_use]
    pub const fn uses_dedicated_web_search(&self) -> bool {
        self.dedicated_web_search
    }

    /// 模型按直连账号身份选择，Provider 必须在发送前核对实际凭据。
    #[must_use]
    pub const fn requires_direct_authentication(&self) -> bool {
        self.requires_direct_authentication
    }

    #[must_use]
    pub const fn provider(&self) -> &ProviderKind {
        &self.provider
    }

    #[must_use]
    pub const fn upstream_model(&self) -> Option<&UpstreamModelId> {
        self.upstream_model.as_ref()
    }

    #[must_use]
    pub const fn emulated_features(&self) -> &BTreeSet<Feature> {
        &self.emulated_features
    }

    #[must_use]
    pub const fn account_scope(&self) -> &Arc<FrozenAccountScope> {
        &self.account_scope
    }
}

/// 一次请求冻结的 Provider 尝试顺序
#[derive(Debug, Clone)]
pub struct RoutingPlan {
    prompt_rewrite: Arc<crate::settings::prompt_rewrite::CompiledPromptRewrite>,
    account_error_protection: Arc<crate::account::CompiledAccountErrorProtection>,
    account_error_protection_revision: u64,
    request_body_limit: usize,
    max_same_account_retries: u32,
    max_retry_after: std::time::Duration,
    pub(crate) overload_wait_action: crate::settings::OverloadWaitAction,
    overload_retry_delays_seconds: Arc<[u32]>,
    pricing: Arc<crate::metering::PricingOverrides>,
    openai_websocket_pool: crate::settings::OpenAiWebSocketPoolSettings,
    openai_request_settings: crate::settings::OpenAiRequestSettings,
    request_location: Option<crate::account::RequestLocation>,
    privacy: Option<Arc<dyn crate::settings::privacy::CompiledPrivacyPolicy>>,
    config_revision: ConfigRevision,
    account_selection_policy: AccountSelectionPolicy,
    operation: OperationKind,
    max_attempts: NonZeroU32,
    account_scope: Arc<FrozenAccountScope>,
    candidates: Arc<[ProviderCandidate]>,
}

impl RoutingPlan {
    #[must_use]
    pub fn prompt_rewrite_rules(
        &self,
        provider: &ProviderKind,
    ) -> Option<Arc<crate::settings::prompt_rewrite::ProviderPromptRules>> {
        self.prompt_rewrite.for_provider(provider)
    }

    #[must_use]
    pub const fn account_error_protection_revision(&self) -> u64 {
        self.account_error_protection_revision
    }

    #[must_use]
    pub fn account_error_protection(&self) -> Arc<crate::account::CompiledAccountErrorProtection> {
        Arc::clone(&self.account_error_protection)
    }

    #[must_use]
    pub const fn max_same_account_retries(&self) -> u32 {
        self.max_same_account_retries
    }

    /// 按同账号已用次数取值，间隔用完后沿用最后一项
    pub(crate) fn overload_retry_delay(&self, retries_used: u32) -> Option<std::time::Duration> {
        if self.overload_wait_action != crate::settings::OverloadWaitAction::RetrySameAccount {
            return None;
        }
        let delays = &self.overload_retry_delays_seconds;
        let seconds = delays
            .get(retries_used as usize)
            .or_else(|| delays.last())?;
        Some(std::time::Duration::from_secs(u64::from(*seconds)))
    }

    /// 本次请求接受的单次 Retry-After 等待上限
    #[must_use]
    pub const fn max_retry_after(&self) -> std::time::Duration {
        self.max_retry_after
    }

    #[must_use]
    pub const fn request_body_limit(&self) -> usize {
        self.request_body_limit
    }

    #[must_use]
    pub fn pricing(&self) -> Arc<crate::metering::PricingOverrides> {
        Arc::clone(&self.pricing)
    }

    /// 本次请求冻结的已编译规则，重试不读取新的全局策略
    #[must_use]
    pub fn privacy(&self) -> Option<Arc<dyn crate::settings::privacy::CompiledPrivacyPolicy>> {
        self.privacy.clone()
    }

    /// 本次请求冻结的全局位置，重试时沿用同一份配置
    #[must_use]
    pub const fn request_location(&self) -> Option<&crate::account::RequestLocation> {
        self.request_location.as_ref()
    }

    #[must_use]
    pub const fn openai_websocket_pool(&self) -> &crate::settings::OpenAiWebSocketPoolSettings {
        &self.openai_websocket_pool
    }

    #[must_use]
    pub const fn openai_request_settings(&self) -> &crate::settings::OpenAiRequestSettings {
        &self.openai_request_settings
    }

    #[must_use]
    pub const fn config_revision(&self) -> ConfigRevision {
        self.config_revision
    }

    #[must_use]
    pub const fn account_selection_policy(&self) -> AccountSelectionPolicy {
        self.account_selection_policy
    }

    #[must_use]
    pub const fn operation(&self) -> OperationKind {
        self.operation
    }

    #[must_use]
    pub const fn max_attempts(&self) -> NonZeroU32 {
        self.max_attempts
    }

    #[must_use]
    pub const fn account_scope(&self) -> &Arc<FrozenAccountScope> {
        &self.account_scope
    }

    #[must_use]
    pub fn candidates(&self) -> &[ProviderCandidate] {
        &self.candidates
    }
}
