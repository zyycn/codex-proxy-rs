//! Host 为系统管理用例提供的进程与操作系统能力

use std::{pin::Pin, sync::Arc};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures::Stream;

use crate::model::system::{
    FileLogMetrics, RelayProbeFailure, SystemOperationAccepted, SystemUpdateChannel,
    SystemUpdateCheck, SystemUpdateDetail, SystemUpdateEvent, SystemUpdateStatus, SystemVersion,
};
use crate::model::{AdminError, AdminErrorKind, Revision, problem::SystemError};

/// 当前 Gateway 的中继诊断端口，目标仅按部署内的实例 ID 解析
#[async_trait]
pub trait RelayProbe: Send + Sync {
    fn source_instance_id(&self) -> &str;
    async fn probe(&self, target: &str) -> Result<(), RelayProbeFailure>;
}

/// Host 已校验并解包的同一更新候选；字节只含发行清单，不含运行配置或凭据
#[derive(Clone)]
pub struct SystemUpdateCandidate {
    pub target_version: String,
    pub release_manifest: Arc<[u8]>,
}

impl std::fmt::Debug for SystemUpdateCandidate {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SystemUpdateCandidate")
            .field("target_version", &self.target_version)
            .field("release_manifest_bytes", &self.release_manifest.len())
            .finish()
    }
}

/// Host 系统操作失败类型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemOperationErrorKind {
    Invalid,
    Conflict,
    Upstream,
    Internal,
}

/// 不泄漏路径、命令行或发布凭据的系统操作错误
#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
pub struct SystemOperationError {
    kind: SystemOperationErrorKind,
    message: String,
    pub(crate) preflight_problem: Option<Box<AdminError>>,
    retry_at: Option<DateTime<Utc>>,
    source: Option<gateway_core::error::ErrorSource>,
    sensitive_context_redacted: bool,
}

// 预检经宿主回传，事件保留阻塞原因，HTTP 响应只读取结构化参数
impl From<SystemError> for SystemOperationError {
    fn from(problem: SystemError) -> Self {
        let message = match &problem {
            SystemError::HistoryConflict { version } => {
                format!("数据库迁移 {version} 的记录与目标版本不一致，请核对迁移记录和发行版本")
            }
            SystemError::SchemaConflict { version, object } => {
                format!("数据库对象 {object} 不符合迁移 {version} 的结构要求，请核对数据库结构")
            }
            _ => problem.to_string(),
        };
        let problem = AdminError::from(problem);
        let kind = match problem.kind() {
            AdminErrorKind::Invalid => SystemOperationErrorKind::Invalid,
            AdminErrorKind::Conflict => SystemOperationErrorKind::Conflict,
            AdminErrorKind::BadGateway => SystemOperationErrorKind::Upstream,
            _ => SystemOperationErrorKind::Internal,
        };
        Self {
            preflight_problem: Some(Box::new(problem)),
            ..Self::new(kind, message)
        }
    }
}

impl SystemOperationError {
    #[must_use]
    pub fn new(kind: SystemOperationErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            preflight_problem: None,
            retry_at: None,
            source: None,
            sensitive_context_redacted: false,
        }
    }

    #[must_use]
    pub fn with_retry_at(mut self, retry_at: DateTime<Utc>) -> Self {
        self.retry_at = Some(retry_at);
        self
    }

    #[must_use]
    pub const fn retry_at(&self) -> Option<DateTime<Utc>> {
        self.retry_at
    }

    #[must_use]
    pub fn with_source(mut self, source: impl Into<gateway_core::error::ErrorSource>) -> Self {
        self.source = Some(source.into());
        self
    }

    #[must_use]
    pub fn redact_sensitive_context(mut self) -> Self {
        self.sensitive_context_redacted = true;
        self
    }

    #[must_use]
    pub const fn sensitive_context_redacted(&self) -> bool {
        self.sensitive_context_redacted
    }

    #[must_use]
    pub fn error_details(&self) -> Option<gateway_core::error::ErrorDetails> {
        gateway_core::error::ErrorDetails::capture(
            self.source.as_ref(),
            None,
            self.sensitive_context_redacted,
        )
    }

    #[must_use]
    pub const fn kind(&self) -> SystemOperationErrorKind {
        self.kind
    }

    /// 返回 Host 已完成脱敏的客户端安全消息
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

/// 每个订阅者独占的系统事件流
pub type SystemUpdateEventStream = Pin<Box<dyn Stream<Item = SystemUpdateEvent> + Send + 'static>>;

/// 只有发行身份和数据库预检均通过后才允许交换文件
pub struct SystemUpdateApproval {
    pub config_revision: Revision,
    pub notice: Option<String>,
}

/// Admin 校验发行身份和升级条件，Host 负责下载、解包和文件交换
#[async_trait]
pub trait SystemUpdatePreflight: Send + Sync {
    async fn validate_update(
        &self,
        candidate: &SystemUpdateCandidate,
        migration_manifest: &[u8],
    ) -> Result<SystemUpdateApproval, SystemOperationError>;

    /// 回滚只恢复已备份的发行文件，不应用向前迁移
    async fn validate_rollback(
        &self,
        candidate: &SystemUpdateCandidate,
    ) -> Result<Revision, SystemOperationError>;

    /// 在文件交换临界点复核全局配置 CAS，不能用较早快照掩盖实例变更
    async fn confirm_revision(&self, expected: Revision) -> Result<(), SystemOperationError>;
}

/// 重启临界区内复查候选与风险确认，不更改插件启用配置
#[async_trait]
pub trait SystemRestartPreflight: Send + Sync {
    async fn prepare(
        &self,
        candidate: Option<SystemUpdateCandidate>,
    ) -> Result<(), SystemOperationError>;
}

/// 版本、自更新、回滚和重启能力；实现唯一归 gateway-host
#[async_trait]
pub trait SystemOperations: Send + Sync {
    /// 未启用文件日志的宿主没有可报告的通道
    fn file_log_metrics(&self) -> Vec<FileLogMetrics> {
        Vec::new()
    }

    async fn version(&self) -> Result<SystemVersion, SystemOperationError>;

    async fn update_detail(
        &self,
        check: SystemUpdateCheck,
        channel: Option<SystemUpdateChannel>,
    ) -> Result<SystemUpdateDetail, SystemOperationError>;

    fn update_events(&self) -> SystemUpdateEventStream;

    async fn perform_update(
        &self,
        target_version: Option<String>,
        channel: Option<SystemUpdateChannel>,
        preflight: Arc<dyn SystemUpdatePreflight>,
    ) -> Result<SystemOperationAccepted, SystemOperationError>;

    async fn update_status(&self) -> Result<SystemUpdateStatus, SystemOperationError>;

    async fn rollback(
        &self,
        preflight: Arc<dyn SystemUpdatePreflight>,
    ) -> Result<SystemOperationAccepted, SystemOperationError>;

    /// 返回下一次启动实际使用的发行；源码运行没有封存发行清单
    async fn restart_candidate(
        &self,
    ) -> Result<Option<SystemUpdateCandidate>, SystemOperationError> {
        Ok(None)
    }

    async fn restart(
        &self,
        preflight: Arc<dyn SystemRestartPreflight>,
    ) -> Result<SystemOperationAccepted, SystemOperationError>;
}
