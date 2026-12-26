//! 备份领域模型、状态机与稳定错误
//!
//! 领域类型只携带事实，不承载基础设施细节
//! Secret 使用 [`secrecy::SecretString`]，
//! 全流程不实现 `Serialize`，避免被错误地写入 wire 或日志
//! 管理员身份等审计事实
//! 只存在于 `admin_audit_events`，本模型不重复保存

use std::fmt;

use chrono::{DateTime, Utc};
use secrecy::SecretString;
use uuid::Uuid;

use super::PageSize;

/// 备份触发来源
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupTriggerKind {
    Manual,
    Scheduled,
}

impl BackupTriggerKind {
    /// 稳定持久化值
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Scheduled => "scheduled",
        }
    }

    /// 解析持久化值
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "manual" => Some(Self::Manual),
            "scheduled" => Some(Self::Scheduled),
            _ => None,
        }
    }
}

impl fmt::Display for BackupTriggerKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// 备份任务状态机（六状态）
///
/// 迁移 `backup_records_lifecycle_ck` 与字段空值语义共同定义合法持久化行；
/// [`Self::allows_transition_to`] 只约束领域内的显式状态迁移，两层都必须满足
/// 删除成功后记录行被硬删除，因此不存在 `deleted` 终态
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BackupStatus {
    Queued,
    Dumping,
    Uploading,
    Completed,
    Failed,
    Deleting,
}

impl BackupStatus {
    /// 稳定持久化值
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Dumping => "dumping",
            Self::Uploading => "uploading",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Deleting => "deleting",
        }
    }

    /// 解析持久化值
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "queued" => Some(Self::Queued),
            "dumping" => Some(Self::Dumping),
            "uploading" => Some(Self::Uploading),
            "completed" => Some(Self::Completed),
            "failed" => Some(Self::Failed),
            "deleting" => Some(Self::Deleting),
            _ => None,
        }
    }

    /// 该状态是否消耗全局活跃名额
    #[must_use]
    pub const fn is_active(self) -> bool {
        matches!(self, Self::Queued | Self::Dumping | Self::Uploading)
    }

    /// 该状态是否允许进入删除流程
    #[must_use]
    pub const fn can_be_deleted(self) -> bool {
        matches!(self, Self::Completed | Self::Failed)
    }

    /// 领域内允许的显式迁移
    #[must_use]
    pub fn allows_transition_to(self, target: BackupStatus) -> bool {
        matches!(
            (self, target),
            (Self::Queued, Self::Dumping)
                | (Self::Queued, Self::Failed)
                | (Self::Dumping, Self::Uploading)
                | (Self::Dumping, Self::Failed)
                | (Self::Uploading, Self::Dumping)
                | (Self::Uploading, Self::Completed)
                | (Self::Uploading, Self::Failed)
                | (Self::Completed, Self::Deleting)
                | (Self::Failed, Self::Deleting)
        )
    }
}

impl fmt::Display for BackupStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// 已通过领域状态机校验的显式迁移
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackupStatusTransition {
    from: BackupStatus,
    to: BackupStatus,
}

impl BackupStatusTransition {
    /// 校验并构造显式迁移；非法状态边返回 `None`
    #[must_use]
    pub fn try_new(from: BackupStatus, to: BackupStatus) -> Option<Self> {
        from.allows_transition_to(to).then_some(Self { from, to })
    }

    /// 迁移要求的当前状态
    #[must_use]
    pub const fn from(self) -> BackupStatus {
        self.from
    }

    /// 迁移完成后的目标状态
    #[must_use]
    pub const fn to(self) -> BackupStatus {
        self.to
    }
}

/// 备份设置中的存储后端
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupStorageBackend {
    S3,
    Gcs,
}

impl BackupStorageBackend {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::S3 => "s3",
            Self::Gcs => "gcs",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "s3" => Some(Self::S3),
            "gcs" => Some(Self::Gcs),
            _ => None,
        }
    }
}

/// GCS 使用运行环境的应用默认凭据，只有 S3 携带连接参数和密钥
#[derive(Debug, Clone)]
pub enum BackupBackend<S> {
    S3 {
        endpoint: String,
        region: String,
        access_key_id: String,
        secret_access_key: S,
        force_path_style: bool,
    },
    Gcs,
}

/// 对象存储目标及后端所需的连接参数
#[derive(Debug, Clone)]
pub struct BackupStorage<S> {
    pub storage_revision: u64,
    pub backend: BackupBackend<S>,
    pub bucket: String,
    pub prefix: String,
}

/// 更新 S3 配置时省略密钥表示沿用已保存的值
pub type UpdateBackupStorageCommand = BackupStorage<Option<SecretString>>;

/// 可供对象存储操作使用的完整配置
pub type BackupStorageConfig = BackupStorage<SecretString>;

/// 调度配置更新命令
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateBackupScheduleCommand {
    pub storage_revision: u64,
    pub schedule_enabled: bool,
    pub cron_expression: String,
    pub retention_days: u32,
    pub retention_count: u32,
}

/// 完整保存的备份设置（含 Secret）
///
/// 只从仓储读取；不实现 `Serialize`，防止 Secret 进入 wire 或日志
#[derive(Clone)]
pub struct BackupSettings {
    pub storage_revision: u64,
    pub storage_backend: BackupStorageBackend,
    pub endpoint: Option<String>,
    pub region: Option<String>,
    pub bucket: Option<String>,
    pub access_key_id: Option<String>,
    pub secret_access_key: Option<SecretString>,
    pub prefix: Option<String>,
    pub force_path_style: bool,
    pub schedule_enabled: bool,
    pub cron_expression: Option<String>,
    /// 记录持久化游标采用的时区，由服务端维护，不是独立部署设置
    pub schedule_timezone: Option<String>,
    pub retention_days: u32,
    pub retention_count: u32,
    pub next_run_at: Option<DateTime<Utc>>,
    pub last_verified_at: Option<DateTime<Utc>>,
    pub updated_at: DateTime<Utc>,
}

impl fmt::Debug for BackupSettings {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BackupSettings")
            .field("storage_revision", &self.storage_revision)
            .field("storage_backend", &self.storage_backend)
            .field("endpoint", &self.endpoint)
            .field("region", &self.region)
            .field("bucket", &self.bucket)
            .field("access_key_id", &self.access_key_id)
            .field("secret_access_key", &self.secret_access_key.is_some())
            .field("prefix", &self.prefix)
            .field("force_path_style", &self.force_path_style)
            .field("schedule_enabled", &self.schedule_enabled)
            .field("cron_expression", &self.cron_expression)
            .field("schedule_timezone", &self.schedule_timezone)
            .field("retention_days", &self.retention_days)
            .field("retention_count", &self.retention_count)
            .field("next_run_at", &self.next_run_at)
            .field("last_verified_at", &self.last_verified_at)
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

impl BackupSettings {
    /// 按后端合并存储字段，版本与验证状态由仓储在实际变更时更新
    pub fn apply_storage_update(&mut self, command: UpdateBackupStorageCommand) {
        self.bucket = Some(command.bucket);
        self.prefix = Some(command.prefix);
        match command.backend {
            BackupBackend::S3 {
                endpoint,
                region,
                access_key_id,
                secret_access_key,
                force_path_style,
            } => {
                self.storage_backend = BackupStorageBackend::S3;
                self.endpoint = Some(endpoint);
                self.region = Some(region);
                self.access_key_id = Some(access_key_id);
                if secret_access_key.is_some() {
                    self.secret_access_key = secret_access_key;
                }
                self.force_path_style = force_path_style;
            }
            BackupBackend::Gcs => {
                self.storage_backend = BackupStorageBackend::Gcs;
                self.endpoint = None;
                self.region = None;
                self.access_key_id = None;
                self.secret_access_key = None;
                self.force_path_style = false;
            }
        }
    }

    /// 当前后端所需的存储配置是否完整
    #[must_use]
    pub fn storage_configured(&self) -> bool {
        BackupStorageConfig::from_settings(self).is_some()
    }

    /// 探测是否已对当前 revision 成功；`last_verified_at` 非空即表示当前配置已通过探针
    #[must_use]
    pub fn storage_verified(&self) -> bool {
        self.last_verified_at.is_some()
    }
}

impl BackupStorageConfig {
    /// 从完整设置推导对象存储配置；设置不完整时返回 `None`
    #[must_use]
    pub fn from_settings(settings: &BackupSettings) -> Option<Self> {
        Some(Self {
            storage_revision: settings.storage_revision,
            bucket: settings.bucket.clone()?,
            prefix: settings.prefix.clone()?,
            backend: match settings.storage_backend {
                BackupStorageBackend::S3 => BackupBackend::S3 {
                    endpoint: settings.endpoint.clone()?,
                    region: settings.region.clone()?,
                    access_key_id: settings.access_key_id.clone()?,
                    secret_access_key: settings.secret_access_key.clone()?,
                    force_path_style: settings.force_path_style,
                },
                BackupStorageBackend::Gcs => BackupBackend::Gcs,
            },
        })
    }
}

/// 一条备份记录
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupRecord {
    pub id: String,
    pub trigger_kind: BackupTriggerKind,
    pub status: BackupStatus,
    pub scheduled_at: Option<DateTime<Utc>>,
    pub object_key: String,
    pub size_bytes: Option<u64>,
    pub sha256: Option<String>,
    pub attempt_count: u32,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    /// 创建时确定的过期时间；手工和计划备份均可设置，到期自动清理
    pub expires_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// 备份记录分页查询
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupRecordListQuery {
    pub page: u32,
    pub page_size: PageSize,
    pub status: Option<BackupStatus>,
    pub trigger: Option<BackupTriggerKind>,
}

/// 备份记录分页结果
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupRecordPage {
    pub items: Vec<BackupRecord>,
    pub total: u64,
    pub page: u32,
    pub page_size: PageSize,
}

impl BackupRecordPage {
    /// 计算总页数；空集合视为一页
    #[must_use]
    pub fn total_pages(&self) -> u32 {
        let size = u64::from(self.page_size.get());
        if self.total == 0 {
            1
        } else {
            self.total.div_ceil(size).min(u64::from(u32::MAX)) as u32
        }
    }
}

/// 入队时核对生成对象 key 所用的存储版本，版本不随任务持久化
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupRecordSeed {
    pub storage_revision: u64,
    pub id: String,
    pub scheduled_at: Option<DateTime<Utc>>,
    pub object_key: String,
    pub created_at: DateTime<Utc>,
    pub expires_at: Option<DateTime<Utc>>,
}

impl BackupRecordSeed {
    #[must_use]
    pub const fn trigger_kind(&self) -> BackupTriggerKind {
        if self.scheduled_at.is_some() {
            BackupTriggerKind::Scheduled
        } else {
            BackupTriggerKind::Manual
        }
    }
}

/// 连接测试结果；只携带稳定阶段与脱敏消息
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionTestResult {
    pub ok: bool,
    pub stage: &'static str,
    pub code: Option<&'static str>,
    pub message: String,
}

/// 对象存储探测阶段
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionTestStage {
    PutObject,
    HeadObject,
    GetObject,
    DeleteObject,
}

impl ConnectionTestStage {
    /// 稳定 wire 值
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PutObject => "putObject",
            Self::HeadObject => "headObject",
            Self::GetObject => "getObject",
            Self::DeleteObject => "deleteObject",
        }
    }
}

/// 上传到对象存储并期望远端校验的归档 metadata
///
/// `size_bytes` 在上传时不写入 metadata，但 `HeadObject` 会返回远端大小，
/// 用于与本地归档校验一致
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupObjectMetadata {
    pub backup_id: String,
    pub sha256: String,
    pub created_at: DateTime<Utc>,
    pub size_bytes: u64,
}

impl BackupObjectMetadata {
    /// 构造上传 metadata
    #[must_use]
    pub const fn new(
        backup_id: String,
        sha256: String,
        created_at: DateTime<Utc>,
        size_bytes: u64,
    ) -> Self {
        Self {
            backup_id,
            sha256,
            created_at,
            size_bytes,
        }
    }
}

/// 短时下载地址结果
#[derive(Clone, PartialEq, Eq)]
pub struct DownloadUrlResult {
    pub url: String,
    pub file_name: String,
    pub expires_in: std::time::Duration,
}

impl fmt::Debug for DownloadUrlResult {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DownloadUrlResult")
            .field("url", &"[REDACTED]")
            .field("file_name", &self.file_name)
            .field("expires_in", &self.expires_in)
            .finish()
    }
}

/// 备份基础设施错误：只携带稳定错误码与脱敏消息
///
/// 该类型不构成第二套 kind 枚举；`gateway-admin` 边界统一映射为既有
/// `AdminErrorKind`
/// 稳定 `error_code` 同时用于任务记录、日志与 UI
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct BackupError {
    code: &'static str,
    message: String,
}

impl BackupError {
    /// 构造基础设施错误
    #[must_use]
    pub const fn new(code: &'static str, message: String) -> Self {
        Self { code, message }
    }

    /// 稳定错误码，例如 `backup.s3_auth_failed`
    #[must_use]
    pub const fn code(&self) -> &'static str {
        self.code
    }

    /// 脱敏后的可操作消息
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }

    /// 清理失败附加到原始终态，不覆盖上传失败或主动取消的分类
    #[must_use]
    pub fn with_cleanup_failure(
        mut self,
        stage: &'static str,
        error: &Self,
        retry_on_expiration: bool,
    ) -> Self {
        let recovery = if retry_on_expiration {
            "等待备份到期清理"
        } else {
            "未安排自动重试"
        };
        self.message.push_str(&format!(
            "；清理阶段 {stage} 失败（{}），{recovery}",
            error.code()
        ));
        self
    }
}

/// 构造稳定错误码常量
pub mod code;

/// 在指定前缀下按 UTC 日期构建入队对象键
pub fn build_object_key(
    prefix: &str,
    backup_id: &str,
    at: DateTime<Utc>,
) -> Result<String, BackupError> {
    let prefix = normalize_prefix(prefix)?;
    Ok(format!("{prefix}/{}", dated_object_key(backup_id, at)))
}

fn dated_object_key(backup_id: &str, at: DateTime<Utc>) -> String {
    format!(
        "{}/{:02}/{:02}/codex-proxy-rs_{}_{}.sql.gz",
        at.format("%Y"),
        at.format("%m"),
        at.format("%d"),
        at.format("%Y%m%d_%H%M%S"),
        short_backup_id(backup_id),
    )
}

/// 下载文件名：`codex-proxy-rs_{短 id}.sql.gz`，与对象 key 的文件名一致
#[must_use]
pub fn build_download_file_name(backup_id: &str) -> String {
    format!("codex-proxy-rs_{}.sql.gz", short_backup_id(backup_id))
}

/// 截取备份 id 的可读短标识：去掉 `backup_` 前缀，最多保留 8 位 hex
#[must_use]
fn short_backup_id(backup_id: &str) -> String {
    let hex = backup_id.strip_prefix("backup_").unwrap_or(backup_id);
    hex.get(..8).unwrap_or(hex).to_owned()
}

/// 规范化并校验对象 prefix
///
/// 返回去掉尾部 `/` 的规范 prefix；空串、前导 `/`、`..` 段、反斜杠和控制字符均拒绝
pub fn normalize_prefix(prefix: &str) -> Result<String, BackupError> {
    if prefix.is_empty() || prefix.starts_with('/') {
        return Err(BackupError::new(
            code::INVALID_CONFIG,
            "存储对象前缀必须非空且不能以前导 / 开头".to_owned(),
        ));
    }
    if prefix.bytes().any(|byte| byte.is_ascii_control()) || prefix.contains('\\') {
        return Err(BackupError::new(
            code::INVALID_CONFIG,
            "存储对象前缀包含非法字符".to_owned(),
        ));
    }
    if prefix.split('/').any(|segment| segment == "..") {
        return Err(BackupError::new(
            code::INVALID_CONFIG,
            "存储对象前缀不能包含 .. 路径段".to_owned(),
        ));
    }
    Ok(prefix.trim_end_matches('/').to_owned())
}

/// 生成新的备份记录 id
#[must_use]
pub fn new_backup_id() -> String {
    format!("backup_{}", Uuid::now_v7().simple())
}

pub(crate) fn backup_expires_at(
    created_at: DateTime<Utc>,
    days: u32,
) -> Result<Option<DateTime<Utc>>, BackupError> {
    if days == 0 {
        return Ok(None);
    }
    created_at
        .checked_add_days(chrono::Days::new(u64::from(days)))
        .map(Some)
        .ok_or_else(|| BackupError::new(code::INVALID_CONFIG, "备份保留天数过大".to_owned()))
}

/// 补跑计划时以实际创建时间生成对象 key 和到期时间
pub(crate) fn build_backup_seed(
    settings: &BackupSettings,
    scheduled_at: Option<DateTime<Utc>>,
    created_at: DateTime<Utc>,
    expires_in_days: u32,
) -> Result<BackupRecordSeed, BackupError> {
    let expires_at = backup_expires_at(created_at, expires_in_days)?;
    let id = new_backup_id();
    let prefix = settings.prefix.as_deref().unwrap_or_default();
    let object_key = if settings.storage_backend == BackupStorageBackend::Gcs && prefix.is_empty() {
        dated_object_key(&id, created_at)
    } else {
        build_object_key(prefix, &id, created_at)?
    };
    Ok(BackupRecordSeed {
        storage_revision: settings.storage_revision,
        id,
        scheduled_at,
        object_key,
        created_at,
        expires_at,
    })
}
