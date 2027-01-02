//! 实例诊断、版本、自更新、回滚与进程重启的语义模型

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// 探测失败只对外报告阶段，不透出内部地址或底层错误
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RelayProbeFailure {
    Draining,
    SourceUnavailable,
    TargetUnavailable,
    Connect,
    Tls,
    Exchange,
    Mismatch,
    Timeout,
}

#[derive(Debug)]
pub struct RelayProbeResult {
    pub source_instance_id: String,
    pub target_instance_id: String,
    pub elapsed_ms: u128,
    pub failure: Option<RelayProbeFailure>,
}

/// 单个文件通道的进程内快照，分开统计普通额度和高严重度预留
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileLogMetrics {
    pub channel: &'static str,
    pub regular: LogQueueMetrics,
    pub reserve: LogQueueMetrics,
    pub rejected_items: u64,
    pub rejected_bytes: u64,
    pub rejected_closed: u64,
    pub rotation: LogTiming,
    pub sync: LogTiming,
    pub sync_failures: u64,
}

/// 已预留但尚未完成批量刷新的记录，包含正在写入的批次
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LogQueueMetrics {
    pub items: usize,
    pub bytes: usize,
    pub peak_items: usize,
    pub peak_bytes: usize,
    pub limit_items: usize,
    pub limit_bytes: usize,
}

/// 原始日志轮转或同步的实际执行时间，单位为微秒
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LogTiming {
    pub count: u64,
    pub last_micros: u64,
    pub max_micros: u64,
}

/// 摘要只读取发布索引，完整详情可按请求刷新
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemUpdateCheck {
    Summary,
    Detail,
    Refresh,
}

/// 本次检查或安装选择的更新稳定性范围，具体版本准入由 Host 判定
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SystemUpdateChannel {
    Stable,
    Alpha,
    Beta,
    Rc,
    #[serde(rename = "exp")]
    Experimental,
}

impl SystemUpdateChannel {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Alpha => "alpha",
            Self::Beta => "beta",
            Self::Rc => "rc",
            Self::Experimental => "exp",
        }
    }
}

/// Host 返回的本次检查通道及当前构建允许选择的范围
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemUpdatePolicy {
    pub channel: SystemUpdateChannel,
    pub available_channels: Vec<SystemUpdateChannel>,
}

/// 当前运行版本及更新检查摘要
///
/// `deployment_mode_label` 之类的本地化字符串由 API 根据原始枚举值生成
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemVersion {
    pub version: String,
    pub instance_id: String,
    pub restart_supported: bool,
    pub git_sha: String,
    pub build_time: String,
    pub deployment_mode: String,
    pub update_channel: String,
    pub latest_version: Option<String>,
    pub has_update: bool,
    pub update_cached: bool,
    pub update_warning: Option<String>,
}

/// 发布源提供的完整更新详情
///
/// 部署模式与构建类型的展示标签归 API；其余字段均为 Host 已确认的原始事实
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemUpdateDetail {
    pub policy: SystemUpdatePolicy,
    pub current_version: String,
    pub latest_version: Option<String>,
    pub has_update: bool,
    pub deployment_mode: String,
    pub build_type: String,
    pub release_url: Option<String>,
    pub notes: Option<String>,
    pub cached: bool,
    pub update_supported: bool,
    pub unsupported_reason: Option<String>,
    pub warning: Option<String>,
    pub retry_at: Option<DateTime<Utc>>,
}

/// 系统操作类型
#[cfg_attr(
    feature = "openapi",
    derive(utoipa::ToSchema),
    schema(rename_all = "lowercase")
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemOperationKind {
    Update,
    Rollback,
    Restart,
}

/// 系统操作状态
#[cfg_attr(
    feature = "openapi",
    derive(utoipa::ToSchema),
    schema(rename_all = "lowercase")
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemOperationStatus {
    Idle,
    Running,
    Succeeded,
    Failed,
}

/// 持久化系统操作的完整状态
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemOperationState {
    pub operation_id: Option<String>,
    pub kind: Option<SystemOperationKind>,
    pub status: SystemOperationStatus,
    pub target_version: Option<String>,
    pub message: Option<String>,
    pub error: Option<String>,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
}

/// 最近一次系统操作及版本交换状态
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemUpdateStatus {
    pub previous_version: Option<String>,
    pub current_version: Option<String>,
    pub need_restart: bool,
    pub operation: SystemOperationState,
}

/// 自更新日志级别
#[cfg_attr(
    feature = "openapi",
    derive(utoipa::ToSchema),
    schema(rename_all = "lowercase")
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemUpdateEventLevel {
    Info,
    Warning,
    Success,
    Error,
}

/// 一条已脱敏的系统更新事件
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemUpdateEvent {
    pub id: String,
    pub operation_id: Option<String>,
    pub level: SystemUpdateEventLevel,
    pub step: Option<String>,
    pub message: String,
    pub terminal: bool,
    pub progress_percent: Option<u8>,
    pub occurred_at: DateTime<Utc>,
}

/// 已受理的异步系统操作；不同 wire shape 由枚举保持为合法状态
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SystemOperationAccepted {
    Update {
        operation_id: String,
        deployment_mode: String,
        message: String,
        target_version: String,
    },
    Rollback {
        operation_id: String,
        message: String,
        need_restart: bool,
    },
    Restart {
        operation_id: String,
        message: String,
    },
}

impl SystemOperationAccepted {
    #[must_use]
    pub const fn kind(&self) -> SystemOperationKind {
        match self {
            Self::Update { .. } => SystemOperationKind::Update,
            Self::Rollback { .. } => SystemOperationKind::Rollback,
            Self::Restart { .. } => SystemOperationKind::Restart,
        }
    }
}

/// 重启前的只读确认快照；目标发行与全局配置版本一起绑定用户确认
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SystemRestartPlan {
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub target_version: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub release_manifest_sha256: Option<String>,
    pub config_revision: u64,
    pub incompatible_plugins: Vec<SystemIncompatiblePlugin>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SystemIncompatiblePlugin {
    pub instance_id: String,
    pub name: String,
    pub reason: String,
}
