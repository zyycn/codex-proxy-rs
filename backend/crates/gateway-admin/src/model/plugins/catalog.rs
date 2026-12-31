//! 插件目录、实例引用的制品和独立的运行诊断

use std::collections::BTreeMap;

use super::{
    InstalledPluginArtifact, PluginArtifactMetadata,
    instances::{PluginInstanceRuntime, PluginInstanceSnapshot, PluginInstanceView},
};

pub enum PluginViewScope<'a> {
    Instances,
    Catalog,
    Detail(&'a str),
}

/// 删除平台前只投影影响数量和管理员配置的别名，不暴露账号内容
#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderImpact {
    pub account_count: u64,
    pub group_membership_count: u64,
    pub active_request_count: u64,
    pub aliases: Vec<String>,
}

pub struct PluginArtifactGroup {
    pub plugin_id: String,
    pub latest_sha256: String,
    pub version_count: u64,
    pub has_accepted: bool,
    pub has_builtin: bool,
}

/// 按最近安装时间排列，制品只包含实例引用和无配置时的展示、初始化候选
pub struct PluginInventory {
    pub provider_impacts: BTreeMap<String, ProviderImpact>,
    pub snapshot: PluginInstanceSnapshot,
    pub groups: Vec<PluginArtifactGroup>,
    pub artifacts: BTreeMap<String, InstalledPluginArtifact>,
}

#[derive(Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginCatalogStatus {
    Unaccepted,
    Unconfigured,
    Enabled,
    Disabled,
    Pending,
    Failed,
    Unknown,
    Incompatible,
}

pub struct PluginCatalogItem {
    pub metadata: PluginArtifactMetadata,
    pub version_count: u64,
    pub status: PluginCatalogStatus,
    /// 同插件存在互斥的启用配置，不包含身份各异的独立平台
    pub multiple_enabled: bool,
    pub current: Option<PluginInstanceView>,
}

pub struct PluginCatalogPage {
    pub items: Vec<PluginCatalogItem>,
    pub total: u64,
    pub config_revision: u64,
    pub pending_count: usize,
}

pub struct PluginDetail {
    pub version_count: u64,
    pub has_builtin: bool,
    pub artifacts: Vec<InstalledPluginArtifact>,
    pub configurations: Vec<PluginInstanceView>,
}

pub struct PluginRuntimeSnapshot {
    pub config_revision: u64,
    pub published_revision: Option<u64>,
    pub pending_count: usize,
    pub instances: BTreeMap<String, PluginInstanceRuntime>,
}
