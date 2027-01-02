//! 插件实例配置、能力绑定、运行状态与版本切换的数据合同

use std::collections::BTreeMap;

use secrecy::SecretString;
use serde::{Deserialize, Serialize};

use crate::model::Revision;

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginFailurePolicy {
    Reject,
    Delegate,
    Observe,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PluginCapabilityBinding {
    pub contribution: String,
    pub stage: String,
    pub order: i32,
    pub failure_policy: PluginFailurePolicy,
    /// 观察绑定选择事件类型；其他能力不设置事件
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<String>,
    #[serde(default)]
    pub client_key_ids: Vec<String>,
    #[serde(default)]
    pub account_group_ids: Vec<String>,
    #[serde(default)]
    pub provider_ids: Vec<String>,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub identity_bindings: Vec<PluginFrontendIdentityBinding>,
}

/// 外部 principal 到既有 Client Key 的显式宿主映射
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PluginFrontendIdentityBinding {
    pub principal: String,
    pub client_key_id: String,
}

impl std::fmt::Debug for PluginFrontendIdentityBinding {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PluginFrontendIdentityBinding")
            .field("principal", &"[REDACTED]")
            .field("client_key_id", &self.client_key_id)
            .finish()
    }
}

/// 配置和 secret 分离；Debug 与 Serialize 不得无意展开实例配置
#[derive(Clone)]
pub struct PluginInstance {
    pub id: String,
    pub name: String,
    pub artifact_sha256: String,
    pub enabled: bool,
    pub trusted_process: bool,
    pub configuration: serde_json::Value,
    pub secrets: BTreeMap<String, SecretString>,
    pub bindings: Vec<PluginCapabilityBinding>,
    pub revision: Revision,
}

#[derive(Clone)]
pub struct PluginInstanceSnapshot {
    pub config_revision: Revision,
    pub instances: Vec<PluginInstance>,
}

pub struct PluginInstanceMutation {
    pub config_revision: Revision,
    pub instance: PluginInstance,
}

/// 控制面展示的单实例运行状态；它描述当前进程观察到的事实，不替代持久启用配置
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginInstanceRuntimeStatus {
    Disabled,
    Unknown,
    AwaitingPublication,
    Preparing,
    Running,
    Blocked,
    PreparationFailed,
    Faulted,
    Draining,
}

/// 已脱敏且可安全返回给管理员的运行失败摘要
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginInstanceRuntimeFailure {
    pub code: String,
    pub message: String,
}

/// 当前发布视图与代次索引的只读诊断
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginInstanceRuntime {
    pub status: PluginInstanceRuntimeStatus,
    pub actual_revision: Option<u64>,
    pub actual_artifact_sha256: Option<String>,
    pub failure: Option<PluginInstanceRuntimeFailure>,
    pub draining_revisions: Vec<u64>,
    pub load: Option<PluginInstanceRuntimeLoad>,
}

/// 当前发布会话的资源占用采样，计数可以重叠且不构成原子快照
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginInstanceRuntimeLoad {
    /// 总在途名额，包含排队、取消确认和仍由响应流持有的调用
    pub active_calls: usize,
    pub executing_calls: usize,
    pub queued_calls: usize,
    pub resuming_calls: usize,
    /// 包含已返回但尚未由插件消费的回调结果
    pub pending_callbacks: usize,
    /// 已交付首结果但尚未收到 End 的流
    pub active_streams: usize,
}

/// 可继续运行的旧接口提示，与无法启用的兼容性错误分开
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginApiDeprecation {
    pub capability: String,
    pub version: u32,
    pub replacement_version: u32,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub introduced_in: Option<String>,
    pub remaining_releases: u32,
    pub migration: String,
}

pub struct PluginInstanceView {
    pub instance: PluginInstance,
    pub configuration_required: bool,
    pub compatibility_warning: Option<String>,
    pub load_error: Option<String>,
    pub api_deprecations: Vec<PluginApiDeprecation>,
    pub running: bool,
    pub published_revision: Option<u64>,
    pub runtime: PluginInstanceRuntime,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConfigurePluginInstance {
    /// 只随本次启动请求传递，不写入实例配置
    pub compatibility_confirmation: Option<PluginCompatibilityConfirmation>,
    /// 创建草稿固定一个 UUID，重试复用同一配置，不能作为编辑已有配置的入口
    pub creation_id: Option<String>,
    /// 编辑时检查用户看到的配置版本，避免覆盖另一窗口已经保存的内容
    pub expected_revision: Option<u64>,
    /// 管理员确认停用的同插件配置，与当前配置在同一事务中切换
    #[serde(default)]
    pub replace_instances: Vec<PluginInstanceReplacement>,
    pub name: String,
    pub artifact_sha256: String,
    pub enabled: bool,
    #[cfg_attr(feature = "openapi", schema(value_type = std::collections::BTreeMap<String, serde_json::Value>))]
    pub configuration: serde_json::Value,
    /// 按字段更新，省略的字段保留，null 清除对应字段
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schema(value_type = BTreeMap<String, Option<String>>, write_only))]
    pub secrets: BTreeMap<String, Option<SecretString>>,
    // 写入时允许省略默认数组，将请求定义与始终包含这些数组的读取视图分开。
    #[cfg_attr(feature = "openapi", schema(inline))]
    pub bindings: Vec<PluginCapabilityBinding>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PluginInstanceReplacement {
    pub id: String,
    pub expected_revision: u64,
}

/// 管理员确认的宿主、实例配置与目标包；不构成永久兼容豁免
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PluginCompatibilityConfirmation {
    pub host_fingerprint: String,
    pub instance_id: String,
    pub instance_revision: u64,
    pub artifact_sha256: String,
}

/// 恢复已安装旧版本的配置快照，并重新通过目标版本校验
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RollbackPluginInstance {
    pub artifact_sha256: String,
    pub expected_revision: u64,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginRollbackTarget {
    pub artifact_sha256: String,
    pub version: String,
    pub platforms: Vec<String>,
}

/// 静态候选不启动插件；实际回滚仍须复验配置、平台和私有状态兼容性
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginRollbackPlan {
    pub instance_revision: u64,
    pub current_version: String,
    pub targets: Vec<PluginRollbackTarget>,
}

/// 版本配置快照只用于服务端恢复，敏感值不实现 Debug 或 Serialize
#[derive(Clone)]
pub struct PluginVersionConfiguration {
    pub configuration: serde_json::Value,
    pub secrets: BTreeMap<String, SecretString>,
    pub bindings: Vec<PluginCapabilityBinding>,
}

/// 切换版本的只读草稿，不包含密钥值，也不会启动插件或写入配置
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginVersionPlan {
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub compatibility_warning: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub compatibility_confirmation: Option<PluginCompatibilityConfirmation>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub load_error: Option<String>,
    pub instance_revision: u64,
    pub artifact_sha256: String,
    #[cfg_attr(feature = "openapi", schema(value_type = std::collections::BTreeMap<String, serde_json::Value>))]
    pub configuration: serde_json::Value,
    pub secret_fields: Vec<String>,
    pub bindings: Vec<PluginCapabilityBinding>,
    pub restored: bool,
}

/// 卸载确认时的实例快照，防止停用或删除后来替换的配置
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UninstallInstance {
    pub id: String,
    #[cfg_attr(feature = "openapi", schema(value_type = u64, minimum = 1))]
    pub revision: Revision,
    pub artifact_sha256: String,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UninstallPlugin {
    pub plugin_id: String,
    pub instances: Vec<UninstallInstance>,
    pub artifacts: Vec<String>,
}
