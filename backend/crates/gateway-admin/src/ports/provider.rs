//! 原生 Provider 管理能力与启动时注册表

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use async_trait::async_trait;
use gateway_core::{
    account::ProviderAccountId,
    operation::Operation,
    routing::{ProviderKind, UpstreamModelId},
    settings::privacy::{
        PrivacyError, PrivacyPolicyCompiler, PrivacyPreviewRequest, PrivacyPreviewResult,
    },
};
use heck::ToUpperCamelCase;

use crate::model::observability::{
    CalculatedBillingBreakdown, DashboardWireProfile, ProviderBillingInput, ReplayAttempt,
    ReplayComparison,
};
use crate::model::provider_credentials::{
    AuthorizationStarted, CompleteAuthorization, ConsumeProviderResetCredit,
    PrepareCredentialImport, PrepareCredentialRefresh, PrepareCredentialRotation,
    PreparedAuthorizationCommit, PreparedCredentialImport, PreparedCredentialRotation,
    ProviderExport, ProviderExportCredentialInput, ProviderModelCatalogDocument, ProviderModels,
    ProviderProfileAvatar, ProviderProfileStatistics, ProviderQuota, ProviderQuotaReadRequest,
    ProviderQuotaRequest, ProviderResetCreditResult, ProviderResetCredits, ProviderSubscription,
    explicit_plan_type, resolve_observed_plan,
};
use crate::model::{
    provider_credentials::{ProviderDocument, ProviderQuotaWindow},
    quota_forecast::QuotaForecastObservation,
};

/// 分页前只读已保存的套餐字段，避免为排序展开全部账号的额度窗口
#[derive(serde::Serialize)]
pub struct QuotaPlanFields {
    pub authentication: &'static str,
    pub plan: &'static [&'static str],
    pub display: Option<&'static [&'static str]>,
}

/// 仅投影已保存的套餐信息，不在分页事务中调用上游或另取连接
pub trait AccountPlanSort: Send + Sync {
    fn quota_fields(&self) -> BTreeMap<String, QuotaPlanFields>;
    fn label(&self, plan: AccountPlan) -> String;
}

pub struct AccountPlan {
    pub provider: String,
    pub authentication: String,
    pub plan_type: Option<String>,
    pub observed_type: Option<String>,
    pub observed_display: Option<String>,
}

/// 按原生 Token 口径计算的报价输入，额外费用由调用方处理
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderUsagePricingInput {
    pub upstream_model_id: String,
    pub service_tier: Option<String>,
    pub usage: gateway_core::metering::Usage,
}

/// 账号目录中的模型与独立额度观测，缺少观测不能解释为可用
#[derive(Debug, Clone)]
pub struct ProviderPeerAccountModels {
    pub credential_revision: gateway_core::account::CredentialRevision,
    pub models: BTreeMap<String, Option<ProviderPeerModelQuota>>,
}

#[derive(Debug, Clone, Copy)]
pub struct ProviderPeerModelQuota {
    pub state: gateway_core::account::QuotaState,
    pub valid_until: std::time::SystemTime,
}

/// Provider 管理失败的稳定分类
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderAdminErrorKind {
    Invalid,
    Unsupported,
    NotFound,
    Conflict,
    /// Provider 已发起不可逆操作，但无法确认最终执行结果
    Ambiguous,
    Unavailable,
    CredentialRefreshRequired,
    BadGateway,
    Internal,
}

/// 不携带 OAuth 请求材料的管理错误
///
/// `message` 是 Provider 局部诊断，可能包含原始上游正文；通用管理用例不得自动把它作为公开文案
/// 只有明确拥有原始诊断合同的调用方才能读取，`Debug` 始终只记录是否存在
/// 公开错误只能由管理端声明的类型构造
#[derive(Clone, thiserror::Error)]
#[error("provider admin operation failed: {kind:?}")]
pub struct ProviderAdminError {
    kind: ProviderAdminErrorKind,
    #[source]
    diagnostic: Option<Arc<ProviderAdminDiagnostic>>,
    pub(crate) problem: Option<Box<crate::model::AdminError>>,
}

impl std::fmt::Debug for ProviderAdminError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProviderAdminError")
            .field("kind", &self.kind)
            .field("message", &self.message().map(|_| "<redacted>"))
            .field(
                "problem",
                &self.public_problem().map(|problem| &problem.type_uri),
            )
            .finish()
    }
}

impl ProviderAdminError {
    #[must_use]
    pub const fn new(kind: ProviderAdminErrorKind) -> Self {
        Self {
            kind,
            diagnostic: None,
            problem: None,
        }
    }

    #[must_use]
    pub fn with_source(mut self, source: impl Into<gateway_core::error::ErrorSource>) -> Self {
        Arc::make_mut(self.diagnostic.get_or_insert_with(Default::default)).source =
            Some(source.into());
        self
    }

    #[must_use]
    pub fn with_message(mut self, message: impl Into<String>) -> Self {
        Arc::make_mut(self.diagnostic.get_or_insert_with(Default::default)).message =
            Some(message.into());
        self
    }

    #[must_use]
    pub fn with_problem(mut self, problem: impl Into<crate::model::AdminError>) -> Self {
        self.problem = Some(Box::new(problem.into()));
        self
    }

    #[must_use]
    pub fn public_problem(&self) -> Option<&crate::model::problem::Problem> {
        self.problem
            .as_deref()
            .map(crate::model::AdminError::problem)
    }

    #[must_use]
    pub const fn kind(&self) -> ProviderAdminErrorKind {
        self.kind
    }

    #[must_use]
    pub fn message(&self) -> Option<&str> {
        self.diagnostic
            .as_ref()
            .and_then(|diagnostic| diagnostic.message.as_deref())
    }
}

impl From<crate::model::problem::ProviderError> for ProviderAdminError {
    fn from(error: crate::model::problem::ProviderError) -> Self {
        Self::from_problem(error.into())
    }
}

impl From<crate::model::problem::AccountError> for ProviderAdminError {
    fn from(error: crate::model::problem::AccountError) -> Self {
        Self::from_problem(error.into())
    }
}

impl ProviderAdminError {
    /// 使用已公开的字段校验响应，只接受固定字段路径，不回传用户填写的内容
    #[must_use]
    pub fn invalid_field(field: &'static str) -> Self {
        Self::from_problem(crate::model::AdminError::validation(vec![
            crate::model::problem::FieldViolation::invalid(field),
        ]))
    }

    fn from_problem(problem: crate::model::AdminError) -> Self {
        use crate::model::AdminErrorKind;
        let kind = match problem.kind() {
            AdminErrorKind::Invalid => ProviderAdminErrorKind::Invalid,
            AdminErrorKind::NotFound => ProviderAdminErrorKind::NotFound,
            AdminErrorKind::Conflict => ProviderAdminErrorKind::Conflict,
            AdminErrorKind::BadGateway => ProviderAdminErrorKind::BadGateway,
            AdminErrorKind::UpstreamResultUnknown => ProviderAdminErrorKind::Ambiguous,
            AdminErrorKind::Unavailable | AdminErrorKind::RateLimited => {
                ProviderAdminErrorKind::Unavailable
            }
            AdminErrorKind::Internal | AdminErrorKind::Forbidden | AdminErrorKind::Unauthorized => {
                ProviderAdminErrorKind::Internal
            }
        };
        Self::new(kind).with_problem(problem)
    }
}

// Provider 局部消息与 typed 来源共用一个不公开的上下文，避免跨用例转换后丢失
#[derive(Debug, Clone, Default, thiserror::Error)]
#[error("{}", message.as_deref().unwrap_or("provider admin dependency failed"))]
struct ProviderAdminDiagnostic {
    message: Option<String>,
    source: Option<gateway_core::error::ErrorSource>,
}

/// 账号事务影响的账号及其中首次创建的账号
#[derive(Clone, Copy)]
pub struct AccountFactsChange<'a> {
    pub ids: &'a [ProviderAccountId],
    pub created_ids: &'a BTreeSet<ProviderAccountId>,
}

impl<'a> AccountFactsChange<'a> {
    #[must_use]
    pub const fn updated(ids: &'a [ProviderAccountId]) -> Self {
        static EMPTY: BTreeSet<ProviderAccountId> = BTreeSet::new();
        Self {
            ids,
            created_ids: &EMPTY,
        }
    }
}

/// 保存、预览与快照共用一个策略实现，Core 只需要编译端口
pub trait PrivacyPolicyAdmin: PrivacyPolicyCompiler {
    fn preview(&self, request: PrivacyPreviewRequest)
    -> Result<PrivacyPreviewResult, PrivacyError>;
}

/// 一个具体 Provider 对管理控制面提供的解析、验证、上游交互与运行时资源回收能力
///
/// 数据变更由 Provider 返回 prepared facts；config revision、审计与 PostgreSQL 事务
/// 全部由 [`crate::ports::store::AccountStore`] 提交
/// 运行时资源通知只在事务成功后发生
#[async_trait]
pub trait ProviderAdmin: Send + Sync {
    /// 额度窗口需要展示本地滚动用量与小时图时才预读，其他账号按需回退到本地统计
    fn needs_rolling_usage_for_quota(&self, _authentication_kind: &str) -> bool {
        false
    }

    /// 独立本地统计不借用模型分组额度的重置时间
    fn account_usage_lookback(&self) -> crate::model::provider_credentials::AccountUsageLookback {
        Default::default()
    }

    fn privacy_policy(&self) -> Option<Arc<dyn PrivacyPolicyAdmin>> {
        None
    }

    /// 批量更新的安装种子没有平台字段，只交给声明该能力的 Provider
    fn supports_installation_seed(&self) -> bool {
        false
    }

    /// 管理端允许为当前 Provider 覆盖的计费档位
    fn supported_pricing_bands(&self) -> &'static [&'static str] {
        &["standard"]
    }

    /// 只读内置价目，没有本地计价能力时返回空目录
    fn pricing_catalog(&self) -> crate::model::pricing::ProviderPricingCatalog {
        Default::default()
    }

    /// 外部参考价到本 Provider 上游模型的对应关系，与内置价共用登记
    fn pricing_source(&self) -> crate::ports::pricing::PricingCatalogSource {
        crate::ports::pricing::PricingCatalogSource::Direct(Default::default())
    }

    fn evaluate_usage_pricing(
        &self,
        _input: &ProviderUsagePricingInput,
        _pricing: Option<&gateway_core::metering::ModelPriceOverride>,
    ) -> Result<Option<gateway_core::metering::CalculatedCostBreakdown>, ProviderAdminError> {
        Err(ProviderAdminError::new(ProviderAdminErrorKind::Unsupported))
    }

    fn provider_kind(&self) -> &ProviderKind;
    /// 与执行 Provider 共用的直连资格，未知实现默认不公开账号
    fn is_direct_account(&self, _authentication_kind: &str) -> bool {
        false
    }

    /// 仅依据本地账号事实判断通用模型资格；未知实现不能宣称完整覆盖
    fn peer_model_eligible(
        &self,
        _account: &crate::model::accounts::AccountRecord,
        _model: &str,
    ) -> Option<bool> {
        None
    }

    /// 批量读取已授权账号的原生模型事实，不访问上游；None 沿用整号额度合同
    async fn peer_model_facts(
        &self,
        _accounts: &[crate::model::accounts::AccountRecord],
    ) -> Result<Option<BTreeMap<String, ProviderPeerAccountModels>>, ProviderAdminError> {
        Ok(None)
    }

    /// 汇总当前凭据与套餐的已知档位，列表查询不触发上游发现
    fn cached_daybreak_tiers(
        &self,
        _account: &crate::model::accounts::AccountRecord,
    ) -> Vec<gateway_protocol::request::Daybreak> {
        Vec::new()
    }

    /// 只读取原生 Provider 能力及账号类型，不执行网络或数据库查询
    fn account_capabilities(
        &self,
        _account_id: &ProviderAccountId,
        _authentication_kind: &str,
    ) -> crate::model::accounts::ProviderAccountCapabilities {
        Default::default()
    }

    /// 提供该 Provider 的可选客户端身份；通用管理层不解释内部字段
    fn client_profile_options(
        &self,
    ) -> Result<gateway_core::account::OpaqueProviderData, ProviderAdminError> {
        Err(ProviderAdminError::new(ProviderAdminErrorKind::Unsupported))
    }

    /// 没有持久选择时使用的 Provider 默认画像；只返回已准备的本地事实
    fn default_client_profile(&self) -> Option<gateway_core::account::OpaqueProviderData> {
        None
    }

    /// 校验并投影客户端身份，结果不含认证或账号材料
    fn preview_client_profile(
        &self,
        _configuration: &gateway_core::account::OpaqueProviderData,
    ) -> Result<gateway_core::account::OpaqueProviderData, ProviderAdminError> {
        Err(ProviderAdminError::new(ProviderAdminErrorKind::Unsupported))
    }

    /// Key 可以继承当前全局画像；额外字段的合法性由对应 Provider 判定
    fn preview_key_client_profile(
        &self,
        key: &gateway_core::account::OpaqueProviderData,
        _global: Option<&gateway_core::account::OpaqueProviderData>,
    ) -> Result<gateway_core::account::OpaqueProviderData, ProviderAdminError> {
        self.preview_client_profile(key)
    }

    /// 在批量更新中合并本地身份；缺省、清除和替换分别保留各自语义，不能执行 I/O
    fn merge_batch_key_profile(
        &self,
        current: Option<&gateway_core::account::OpaqueProviderData>,
        update: Option<&Option<gateway_core::account::OpaqueProviderData>>,
        installation_seed: Option<uuid::Uuid>,
    ) -> Result<Option<gateway_core::account::OpaqueProviderData>, ProviderAdminError> {
        if installation_seed.is_some() {
            return Err(ProviderAdminError::new(ProviderAdminErrorKind::Unsupported));
        }
        Ok(update.map_or_else(|| current.cloned(), Clone::clone))
    }

    /// 仅根据 ID 能确定的展示名称；依赖上游描述的 Provider 返回空值
    fn plan_type_display(&self, plan_type: &str) -> Option<String> {
        Some(default_plan_type_display(plan_type))
    }

    fn quota_plan_fields(&self) -> Option<QuotaPlanFields> {
        None
    }

    /// 账号已经由控制面提交为不可调度状态，释放 Provider 持有的账号级运行时资源
    ///
    /// 无账号级运行时资源的 Provider 不需要执行额外操作
    /// 该通知发生在 Store 事务
    /// 成功之后，不参与事务成败，也不得恢复或改写已经提交的账号状态
    async fn account_unavailable(&self, account_id: &ProviderAccountId);

    /// 账号资格事实已经由控制面提交，失效 Provider 持有的可重建派生状态
    ///
    /// 该通知发生在 Store 事务成功之后、下一份 RuntimeSnapshot 编译之前；通知
    /// 不参与已提交事务成败
    /// 没有账号派生状态的 Provider 可使用默认空实现
    async fn account_facts_changed(&self, _change: AccountFactsChange<'_>) {}

    /// 选择本批变更后需要观察额度的账号，提交、发布及互联分派由 Admin 负责
    async fn quota_observation_targets(
        &self,
        change: AccountFactsChange<'_>,
    ) -> Vec<ProviderAccountId> {
        change.ids.to_vec()
    }

    /// 平台设置由所属 Provider 校验，空对象表示使用平台默认值
    fn validate_settings(
        &self,
        settings: &gateway_core::account::OpaqueProviderData,
    ) -> Result<(), ProviderAdminError> {
        if settings.expose_to_provider().is_empty() {
            Ok(())
        } else {
            Err(ProviderAdminError::new(ProviderAdminErrorKind::Unsupported))
        }
    }

    /// 生成一次连接测试所需的 Provider-owned operation；Core 负责实际执行与落账
    async fn connection_test_operation(
        &self,
        upstream_model: &UpstreamModelId,
        input_text: &str,
    ) -> Result<Operation, ProviderAdminError>;

    /// 返回该 Provider 实际持有的 Dashboard 上游身份画像
    fn dashboard_wire_profile(&self) -> Option<DashboardWireProfile>;

    fn configured_wire_profile(
        &self,
        _configuration: &gateway_core::account::OpaqueProviderData,
    ) -> Option<DashboardWireProfile> {
        self.dashboard_wire_profile()
    }

    /// 解释本平台已采集的出站证据，缺少比较能力时保留未知状态
    fn compare_replay(&self, _before: &ReplayAttempt, _first: &ReplayAttempt) -> ReplayComparison {
        ReplayComparison::default()
    }

    /// 使用 Provider-owned 价格规则恢复持久请求的逐项费用
    /// 未保存的长上下文计费标记不得从当前价格反推
    fn calculated_billing(
        &self,
        input: &ProviderBillingInput,
    ) -> Result<Option<CalculatedBillingBreakdown>, ProviderAdminError>;

    async fn prepare_import(
        &self,
        command: PrepareCredentialImport,
    ) -> Result<PreparedCredentialImport, ProviderAdminError>;

    async fn start_authorization(
        &self,
        pending: crate::model::provider_credentials::PendingAuthorizationMutation,
    ) -> Result<AuthorizationStarted, ProviderAdminError>;

    async fn complete_authorization(
        &self,
        command: CompleteAuthorization,
    ) -> Result<PreparedAuthorizationCommit, ProviderAdminError>;

    async fn prepare_rotation(
        &self,
        command: PrepareCredentialRotation,
    ) -> Result<PreparedCredentialRotation, ProviderAdminError>;

    async fn prepare_refresh(
        &self,
        command: PrepareCredentialRefresh,
    ) -> Result<PreparedCredentialRotation, ProviderAdminError>;

    /// 可公开的账号连接设置；实现只能显式投影非敏感字段，不能返回凭据原文
    async fn account_configuration(
        &self,
        _account_id: &ProviderAccountId,
    ) -> Result<Option<ProviderDocument>, ProviderAdminError> {
        Ok(None)
    }

    async fn quota(
        &self,
        request: ProviderQuotaRequest,
    ) -> Result<ProviderQuota, ProviderAdminError>;

    /// 只读投影当前页额度，返回值与输入逐项对应，单个失败不影响其他账号
    /// 没有批量存储能力的 Provider 继续使用原有单账号语义
    async fn read_quotas(
        &self,
        requests: &[ProviderQuotaReadRequest<'_>],
    ) -> Vec<Result<ProviderQuota, ProviderAdminError>> {
        futures::future::join_all(requests.iter().map(|request| async {
            let account_id = ProviderAccountId::new(request.account.id.clone())
                .map_err(|_| ProviderAdminError::new(ProviderAdminErrorKind::Invalid))?;
            self.quota(ProviderQuotaRequest {
                account_id,
                refresh: false,
                rolling_usage: request.rolling_usage.cloned(),
            })
            .await
        }))
        .await
    }

    /// 仅依据账号类型声明 CPR 连接能力，通用用例不解析 Provider 凭据
    fn peer_authentication_kinds(&self) -> &[&str] {
        &[]
    }

    fn supports_peer_connection(&self, authentication_kind: &str) -> bool {
        self.peer_authentication_kinds()
            .contains(&authentication_kind)
    }

    /// 从本轮加载的凭据提取连接材料，避免在校验连接版本后另读一份凭据
    fn peer_connection(
        &self,
        _loaded: &gateway_core::account::LoadedCredential,
    ) -> Result<Option<super::peer::PeerConnection>, ProviderAdminError> {
        Ok(None)
    }

    /// 解释成功推理响应的额度头，证据不足时不标记点数
    fn response_used_quota_credits(&self, _headers: &serde_json::Value) -> bool {
        false
    }

    /// 历史文档由 Provider 按稳定窗口键解释，不支持的 Provider 不扫描请求记录
    fn quota_history_parser(&self) -> Option<crate::model::quota_history::QuotaHistoryParser> {
        None
    }

    /// 历史观测的协议字段仅由具体 Provider 解释；不支持时保留累计估算
    fn quota_forecast_observation(
        &self,
        _document: &ProviderDocument,
        _window: &ProviderQuotaWindow,
    ) -> Option<QuotaForecastObservation> {
        None
    }

    /// 按目录快照查询订阅，发送前核对身份、凭据版本和预期代理
    async fn subscription(
        &self,
        _account: &crate::model::accounts::AccountRecord,
        _expected_proxy: Option<&gateway_core::account::OutboundProxy>,
    ) -> Result<Option<ProviderSubscription>, ProviderAdminError> {
        Err(ProviderAdminError::new(ProviderAdminErrorKind::Unsupported))
    }

    async fn devices(
        &self,
        _account_id: &ProviderAccountId,
    ) -> Result<crate::model::account_devices::AccountDevices, ProviderAdminError> {
        Err(ProviderAdminError::new(ProviderAdminErrorKind::Unsupported))
    }

    async fn sign_out_devices(
        &self,
        _account_id: &ProviderAccountId,
        _version: &str,
        _operation: crate::model::account_devices::DeviceSignOut,
    ) -> Result<crate::model::account_devices::DeviceSignOutResult, ProviderAdminError> {
        Err(ProviderAdminError::new(ProviderAdminErrorKind::Unsupported))
    }

    async fn profile_statistics(
        &self,
        _account_id: &ProviderAccountId,
    ) -> Result<ProviderProfileStatistics, ProviderAdminError> {
        Err(ProviderAdminError::new(ProviderAdminErrorKind::Unsupported))
    }

    /// 打开 Provider 官方头像字节流；不支持该能力的 Provider 使用默认拒绝
    async fn profile_avatar(
        &self,
        _account_id: &ProviderAccountId,
    ) -> Result<ProviderProfileAvatar, ProviderAdminError> {
        Err(ProviderAdminError::new(ProviderAdminErrorKind::Unsupported))
    }

    /// 查询 Provider 主动额度重置卡；不支持该能力的 Provider 使用默认拒绝
    async fn reset_credits(
        &self,
        _account_id: &ProviderAccountId,
    ) -> Result<ProviderResetCredits, ProviderAdminError> {
        Err(ProviderAdminError::new(ProviderAdminErrorKind::Unsupported))
    }

    /// 消费 Provider 主动额度重置卡；不支持该能力的 Provider 使用默认拒绝
    async fn consume_reset_credit(
        &self,
        _command: ConsumeProviderResetCredit,
    ) -> Result<ProviderResetCreditResult, ProviderAdminError> {
        Err(ProviderAdminError::new(ProviderAdminErrorKind::Unsupported))
    }

    async fn models(
        &self,
        account_id: &ProviderAccountId,
        refresh: bool,
    ) -> Result<ProviderModels, ProviderAdminError>;

    /// 导出该账号的 Provider 原生模型目录正文；不提供原生目录的 Provider 使用默认拒绝
    async fn model_catalog_document(
        &self,
        _account_id: &ProviderAccountId,
    ) -> Result<ProviderModelCatalogDocument, ProviderAdminError> {
        Err(ProviderAdminError::new(ProviderAdminErrorKind::Unsupported))
    }

    async fn export_credentials(
        &self,
        credentials: Vec<ProviderExportCredentialInput>,
    ) -> Result<ProviderExport, ProviderAdminError>;
}

/// 内置 Provider 在启动时一次交付数据面、管理面与后台任务
pub struct ProviderBundle {
    pub core: Arc<dyn gateway_core::engine::provider::Provider>,
    pub admin: Arc<dyn ProviderAdmin>,
    pub workers: Vec<gateway_core::task::WorkerContribution>,
}

// 组合根必须提供全部声明项。查询侧只消费同一份静态身份，不依赖具体实现或当前账号目录
macro_rules! builtin_providers {
    ($($kind:ident),+ $(,)?) => {
        /// 本版本随宿主一起交付的 Provider
        pub struct BuiltinProviders {
            $(pub $kind: ProviderBundle,)+
        }

        impl BuiltinProviders {
            /// 即使平台当前没有账号或模型，仍能识别其历史用量
            pub const KINDS: &[&str] = &[$(stringify!($kind)),+];

            /// 校验数据面、管理面与查询身份后交给组合根注册
            ///
            /// # Errors
            /// 任一平台声明的身份不一致时拒绝启动
            pub fn into_bundles(self) -> Result<[ProviderBundle; Self::KINDS.len()], ProviderAdminError> {
                let bundles = [$(self.$kind),+];
                for (kind, bundle) in Self::KINDS.iter().copied().zip(&bundles) {
                    if bundle.core.name() != kind || bundle.admin.provider_kind().as_str() != kind {
                        return Err(ProviderAdminError::new(ProviderAdminErrorKind::Conflict));
                    }
                }
                Ok(bundles)
            }
        }
    };
}

builtin_providers!(openai, xai, antigravity);

/// 启动时注册原生 Provider，按 ProviderKind 查找管理能力
#[derive(Clone)]
pub struct ProviderAdminRegistry {
    providers: Arc<BTreeMap<ProviderKind, Arc<dyn ProviderAdmin>>>,
    privacy: Option<Arc<dyn PrivacyPolicyAdmin>>,
    installation_seed_owner: Option<ProviderKind>,
}

impl AccountPlanSort for ProviderAdminRegistry {
    fn quota_fields(&self) -> BTreeMap<String, QuotaPlanFields> {
        self.providers
            .iter()
            .filter_map(|(kind, provider)| Some((kind.to_string(), provider.quota_plan_fields()?)))
            .collect()
    }

    fn label(&self, mut plan: AccountPlan) -> String {
        if plan.authentication == "api_key" {
            return "API".to_owned();
        }
        let quota = ProviderQuota {
            plan_type: plan.observed_type,
            plan_type_display: plan
                .observed_display
                .filter(|label| !label.trim().is_empty()),
            ..Default::default()
        };
        self.resolve_account_plan(&plan.provider, &mut plan.plan_type, Some(&quota))
            .unwrap_or_else(|| "未知套餐".to_owned())
    }
}

impl ProviderAdminRegistry {
    pub(crate) fn pricing_source_scope(&self) -> crate::ports::pricing::PricingSourceScope {
        crate::ports::pricing::PricingSourceScope {
            catalogs: self
                .providers
                .iter()
                .map(|(kind, provider)| (kind.to_string(), provider.pricing_source()))
                .collect(),
        }
    }

    pub(crate) fn registered(&self) -> BTreeMap<ProviderKind, Arc<dyn ProviderAdmin>> {
        self.providers.as_ref().clone()
    }

    pub(crate) fn supported_pricing_bands(&self) -> BTreeMap<String, Vec<String>> {
        self.providers
            .iter()
            .map(|(kind, provider)| {
                let bands = provider
                    .supported_pricing_bands()
                    .iter()
                    .map(|&band| band.to_owned())
                    .collect();
                (kind.to_string(), bands)
            })
            .collect()
    }

    pub fn pricing_catalog(&self) -> gateway_core::metering::PricingOverrides {
        self.providers
            .iter()
            .map(|(kind, provider)| (kind.as_str().to_owned(), provider.pricing_catalog()))
            .collect()
    }

    /// 创建无重复 ProviderKind 的注册表
    ///
    /// # Errors
    ///
    /// 占用插件命名空间、重复注册同一 ProviderKind 或同一全局设置的处理者时返回 Conflict
    pub fn new(
        providers: impl IntoIterator<Item = Arc<dyn ProviderAdmin>>,
    ) -> Result<Self, ProviderAdminError> {
        let mut registered = BTreeMap::new();
        let mut privacy = None;
        let mut installation_seed_owner = None;
        for provider in providers {
            let kind = provider.provider_kind().clone();
            if kind.is_plugin() {
                return Err(ProviderAdminError::new(ProviderAdminErrorKind::Conflict));
            }
            if let Some(policy) = provider.privacy_policy()
                && privacy.replace(policy).is_some()
            {
                return Err(ProviderAdminError::new(ProviderAdminErrorKind::Conflict));
            }
            if provider.supports_installation_seed()
                && installation_seed_owner.replace(kind.clone()).is_some()
            {
                return Err(ProviderAdminError::new(ProviderAdminErrorKind::Conflict));
            }
            if registered.insert(kind, provider).is_some() {
                return Err(ProviderAdminError::new(ProviderAdminErrorKind::Conflict));
            }
        }
        Ok(Self {
            providers: Arc::new(registered),
            privacy,
            installation_seed_owner,
        })
    }

    #[must_use]
    pub fn privacy_compiler(&self) -> Option<Arc<dyn PrivacyPolicyCompiler>> {
        self.privacy
            .clone()
            .map(|policy| policy as Arc<dyn PrivacyPolicyCompiler>)
    }

    pub(crate) fn privacy_policy(&self) -> Result<&dyn PrivacyPolicyAdmin, ProviderAdminError> {
        self.privacy
            .as_deref()
            .ok_or_else(|| ProviderAdminError::new(ProviderAdminErrorKind::Unsupported))
    }

    pub(crate) fn installation_seed_owner(&self) -> Result<&ProviderKind, ProviderAdminError> {
        self.installation_seed_owner
            .as_ref()
            .ok_or_else(|| ProviderAdminError::new(ProviderAdminErrorKind::Unsupported))
    }

    pub fn require(
        &self,
        provider_kind: &ProviderKind,
    ) -> Result<Arc<dyn ProviderAdmin>, ProviderAdminError> {
        self.providers
            .get(provider_kind)
            .cloned()
            .ok_or_else(|| ProviderAdminError::new(ProviderAdminErrorKind::Unsupported))
    }

    /// 账号目录与关联列表共用套餐补全和展示规则，已知账号套餐优先于额度快照
    pub(crate) fn resolve_account_plan(
        &self,
        provider_kind: &str,
        plan_type: &mut Option<String>,
        quota: Option<&ProviderQuota>,
    ) -> Option<String> {
        if let Some(quota) = quota
            && let Some(display) = resolve_observed_plan(
                plan_type,
                quota.plan_type.as_deref(),
                quota.plan_type_display.as_deref(),
            )
        {
            return Some(display.to_owned());
        }
        self.plan_type_display(provider_kind, plan_type.as_deref())
    }

    /// 账号页和 Dashboard 共用 Provider 的最终展示名称，不改写官方拼写或原始套餐值
    pub(crate) fn plan_type_display(
        &self,
        provider_kind: &str,
        plan_type: Option<&str>,
    ) -> Option<String> {
        let plan_type = explicit_plan_type(plan_type)?.trim();
        let provider = ProviderKind::new(provider_kind.to_owned())
            .ok()
            .and_then(|kind| self.require(&kind).ok());
        provider.map_or_else(
            || Some(default_plan_type_display(plan_type)),
            |provider| provider.plan_type_display(plan_type),
        )
    }

    /// 返回所有已注册 Provider 的 Dashboard 上游身份画像
    pub fn dashboard_wire_profiles(
        &self,
        configurations: &std::collections::BTreeMap<
            ProviderKind,
            gateway_core::account::OpaqueProviderData,
        >,
    ) -> Vec<DashboardWireProfile> {
        self.providers
            .iter()
            .filter_map(|(kind, provider)| match configurations.get(kind) {
                Some(configuration) => provider.configured_wire_profile(configuration),
                None => provider.dashboard_wire_profile(),
            })
            .collect()
    }

    /// 按平台计算请求费用
    pub fn calculated_billing(
        &self,
        provider_kind: &ProviderKind,
        input: &ProviderBillingInput,
    ) -> Result<Option<CalculatedBillingBreakdown>, ProviderAdminError> {
        self.require(provider_kind)?.calculated_billing(input)
    }
}

fn default_plan_type_display(plan_type: &str) -> String {
    plan_type.replace('+', " Plus ").to_upper_camel_case()
}
