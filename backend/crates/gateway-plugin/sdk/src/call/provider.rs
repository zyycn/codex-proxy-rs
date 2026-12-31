//! 独立 Provider 的注册、执行与实例自有账号、目录合同

use serde::{Deserialize, Serialize};

use super::{
    catalog::ModelPresentation, middleware::RequestFeature, model::ExecutionEncodingError,
    upstream_adapter,
};

pub use super::upstream_adapter::{
    UpstreamAdapterEvent as ProviderEvent, UpstreamPath, UpstreamPathPurpose, UpstreamTransport,
};

pub const REGISTER_METHOD: &str = "provider.register";
pub const EXECUTE_METHOD: &str = "provider.execute";

pub const LIST_PROVIDER_ACCOUNTS: &str = "host.accounts.list_provider_accounts";
pub const SAVE_PROVIDER_ACCOUNT: &str = "host.accounts.save_provider_account";
pub const DELETE_PROVIDER_ACCOUNT: &str = "host.accounts.delete_provider_account";
pub const PROVIDER_CREDENTIAL: &str = "host.credentials.provider_credential";
pub const LIST_PROVIDER_GROUPS: &str = "host.groups.list_provider_groups";
pub const CHANGE_PROVIDER_GROUPS: &str = "host.groups.change_provider_groups";
pub const PROVIDER_MODELS: &str = "host.models.provider_models";
pub const PUBLISH_PROVIDER_MODELS: &str = "host.models.publish_provider_models";

/// 每实例声明一个平台，协议和认证标识由插件定义
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderRegistration {
    pub provider_id: String,
    pub display_name: String,
    pub authentication_kinds: Vec<String>,
    /// 需要宿主托管出站时填写，省略时由插件自行执行
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream: Option<ProviderUpstream>,
    pub protocol: String,
    /// 首次发布自有目录之前使用的注册目录
    pub models: Vec<ProviderModel>,
}

/// 使用宿主托管出站时的传输配置
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderUpstream {
    pub base_url: String,
    /// 未标注的路径按推理用途处理
    #[serde(default)]
    pub paths: Vec<UpstreamPath>,
    pub transport: UpstreamTransport,
}

/// 目录声明和实际执行共用的操作标识
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderOperation {
    Generate,
    GenerateImage,
    Search,
    CountTokens,
}

/// 平台模型的可见名称、实际发送目标与资格约束
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderModel {
    /// 平台内短名，由宿主添加平台前缀
    pub id: String,
    pub upstream_model: String,
    /// 空列表允许本实例内所有满足其他条件的账号
    pub account_ids: Vec<String>,
    pub operations: Vec<ProviderOperation>,
    pub features: Vec<RequestFeature>,
    pub max_output_tokens: Option<u64>,
    pub presentation: ModelPresentation,
    /// 无价目表示未知，不能据此推断为免费
    pub price: Option<ProviderPrice>,
}

/// 按 token 单价结算，或由插件按自身配置上报美元费用
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProviderPrice {
    Tokens {
        input_per_million: String,
        output_per_million: String,
        cached_input_per_million: Option<String>,
    },
    Plugin {
        configuration: serde_json::Value,
    },
}

/// 当前尝试的只读执行事实，原始正文位于独立的二进制段
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderRequest {
    pub provider_id: String,
    pub operation: ProviderOperation,
    pub upstream_model: String,
    pub client_key_id: String,
    pub account_id: String,
    pub credential_revision: u64,
    pub authentication_kind: String,
    pub credential: ProviderCredential,
    pub price: Option<ProviderPrice>,
    pub protocol: String,
    pub client_transport: String,
    pub fast_mode: String,
    pub request_elapsed_ms: u64,
    #[serde(with = "crate::http::pairs")]
    pub headers: Vec<(String, Vec<u8>)>,
}

impl ProviderRequest {
    /// 将当前尝试的元数据与原始正文编码为一个请求
    ///
    /// # Errors
    /// 元数据无法序列化或请求分段超过协议长度时返回错误
    pub fn encode(self, body: Vec<u8>) -> Result<Vec<u8>, ExecutionEncodingError> {
        upstream_adapter::encode_request(self, body)
    }

    /// 解码并分离请求元数据和原始正文
    ///
    /// # Errors
    /// 帧标识、长度或元数据与独立平台合同不符时返回错误
    pub fn decode(bytes: &[u8]) -> Result<(Self, Vec<u8>), ExecutionEncodingError> {
        upstream_adapter::decode_request(bytes)
    }
}

/// 实例所属账号的管理视图，不含凭据
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderAccount {
    pub account_id: String,
    pub resource_key: String,
    pub name: String,
    pub enabled: bool,
    pub authentication_kind: String,
    pub credential_revision: u64,
    pub revision: u64,
    pub group_ids: Vec<String>,
    pub max_concurrency: u32,
    pub requests_per_minute: u32,
    pub proxy_id: Option<String>,
    pub expires_at_ms: Option<i64>,
    pub unavailable_until_ms: Option<i64>,
}

/// 由插件定义的凭据材料，执行和管理调用使用二进制载荷传输，禁止写入诊断
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderCredential {
    pub schema_version: u32,
    pub material: serde_json::Value,
}

/// 读取指定账号和精确版本的凭据
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderCredentialRequest {
    pub account_id: String,
    pub credential_revision: u64,
}

/// 以实例内稳定资源键定位账号，创建时必须提供凭据
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SaveProviderAccount {
    pub resource_key: String,
    pub name: String,
    pub enabled: bool,
    pub authentication_kind: String,
    pub max_concurrency: u32,
    pub requests_per_minute: u32,
    pub proxy_id: Option<String>,
    pub expires_at_ms: Option<i64>,
    pub unavailable_until_ms: Option<i64>,
    pub expected_revision: Option<u64>,
    /// 更新时省略凭据保留原值
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credential: Option<ProviderCredential>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeleteProviderAccount {
    pub account_id: String,
    pub expected_revision: u64,
}

/// 管理员为平台账号选择分组时可见的影响范围
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderGroup {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub key_count: u64,
}

/// 只替换本实例一个账号的分组关系，空列表表示撤销该账号的全部分组授权
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChangeProviderGroups {
    pub account_id: String,
    pub expected_revision: u64,
    pub group_ids: Vec<String>,
}

/// 版本零表示沿用注册目录，正版本的空列表表示已显式撤下全部模型
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderCatalog {
    pub revision: u64,
    pub models: Vec<ProviderModel>,
}

/// 按目录版本完整替换本实例的模型
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublishProviderModels {
    pub expected_revision: u64,
    pub models: Vec<ProviderModel>,
}
