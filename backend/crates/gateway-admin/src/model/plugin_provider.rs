//! 独立 Provider 的自有账号、授权、凭据与可发布模型目录

use serde::{Deserialize, Serialize};

/// 插件平台使用独立命名空间，作为平台主键和公开模型名前缀
#[must_use]
pub fn valid_provider_id(id: &str) -> bool {
    id.len() <= 64
        && id.strip_prefix("p-").is_some_and(|slug| {
            !slug.is_empty()
                && !slug.starts_with('-')
                && !slug.ends_with('-')
                && slug
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        })
}

/// 认证方式由插件命名，宿主只限制持久化标识的长度和控制字符
#[must_use]
pub fn valid_authentication_kind(kind: &str) -> bool {
    kind.len() <= 128 && !kind.trim().is_empty() && !kind.chars().any(char::is_control)
}

/// 实例自有账号的公开事实，不携带凭据材料
#[derive(Clone, Debug, PartialEq, Eq)]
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

/// 插件解释带版本的凭据文档，持久化和读取边界才显式展开
pub type ProviderCredential = secrecy::SecretString;

/// 新建按资源键去重，替换须提交当前账号版本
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
    pub credential: Option<ProviderCredential>,
}

pub struct DeleteProviderAccount {
    pub account_id: String,
    pub expected_revision: u64,
}

pub struct ProviderCredentialRequest {
    pub account_id: String,
    pub credential_revision: u64,
}

/// 授权页只需要展示分组和关联的 Key 数量
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderGroup {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub key_count: u64,
}

/// 仅替换本实例指定账号的分组关系
pub struct ChangeProviderGroups {
    pub account_id: String,
    pub expected_revision: u64,
    pub group_ids: Vec<String>,
}

/// 执行端口传入宿主已冻结的目标和获准分组，出站前复核当前权限
#[derive(Debug, Clone)]
pub struct ProviderExecutionCheck {
    pub account_id: String,
    pub credential_revision: u64,
    pub client_key_id: String,
    pub account_revision: u64,
    /// 实际上游模型，无模型端点须同时满足账号和分组的无限制策略
    pub model_id: Option<String>,
    pub provider_id: String,
    pub group_ids: Vec<String>,
    pub catalog_revision: u64,
    pub proxy_id: Option<String>,
}

/// 目录保存本地短名和账号限制，能力、价目与展示字段由 Runtime 校验
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderModel {
    pub id: String,
    pub upstream_model: String,
    pub account_ids: Vec<String>,
    pub definition: serde_json::Value,
}

/// 版本零使用注册目录，正版本的空目录表示主动撤下
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderCatalog {
    pub revision: u64,
    pub models: Vec<ProviderModel>,
}

pub struct PublishProviderModels {
    pub expected_revision: u64,
    pub models: Vec<ProviderModel>,
}

/// 同一持久化快照内取得的目录和账号归属，仅供准备发布集合
#[derive(Debug, Clone, Default)]
pub struct ProviderSnapshot {
    pub catalog: ProviderCatalog,
    pub account_ids: Vec<String>,
}
