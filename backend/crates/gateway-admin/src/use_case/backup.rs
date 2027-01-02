//! 备份配置、手动创建、下载与删除用例

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use gateway_core::{lifecycle::CancellationToken, runtime::SnapshotControl};
use secrecy::ExposeSecret as _;

use crate::model::{
    AdminError, MutationContext,
    audit::{MutationAuditIntent, MutationAuditOperation},
    backup::{
        BackupError as BackupFailure, BackupRecord, BackupRecordListQuery, BackupRecordPage,
        BackupSettings, BackupStatus, BackupStorageConfig, ConnectionTestResult, DownloadUrlResult,
        UpdateBackupScheduleCommand, UpdateBackupStorageCommand, backup_expires_at,
        build_backup_seed, code,
    },
    problem::BackupError,
};
use crate::ports::{
    backup::{BackupArchive, BackupObjectStorePort, BackupRepository, DatabaseDumpPort},
    store::AuthStore,
};

use super::map_store_error;

/// 默认下载地址有效期
const DOWNLOAD_TTL: Duration = Duration::from_secs(5 * 60);

/// API 消费的备份管理服务
#[async_trait]
pub trait BackupService: Send + Sync {
    async fn load_settings(&self) -> Result<BackupSettings, AdminError>;

    async fn update_storage(
        &self,
        context: &MutationContext,
        command: UpdateBackupStorageCommand,
    ) -> Result<BackupSettings, AdminError>;

    async fn update_schedule(
        &self,
        context: &MutationContext,
        command: UpdateBackupScheduleCommand,
    ) -> Result<BackupSettings, AdminError>;

    async fn test_connection(
        &self,
        context: &MutationContext,
        storage_revision: u64,
    ) -> Result<ConnectionTestResult, AdminError>;

    async fn create_backup(
        &self,
        context: &MutationContext,
        expires_in_days: Option<u32>,
    ) -> Result<BackupRecord, AdminError>;

    async fn list_records(
        &self,
        query: BackupRecordListQuery,
    ) -> Result<BackupRecordPage, AdminError>;

    async fn download_url(
        &self,
        context: &MutationContext,
        backup_id: &str,
    ) -> Result<DownloadUrlResult, AdminError>;

    async fn delete_backup(
        &self,
        context: &MutationContext,
        backup_id: &str,
    ) -> Result<BackupRecord, AdminError>;
}

pub(crate) struct DefaultBackupService {
    timezone: gateway_core::time::DeploymentTimeZone,
    repository: Arc<dyn BackupRepository>,
    object_store: Arc<dyn BackupObjectStorePort>,
    auth: Arc<dyn AuthStore>,
    snapshot: Arc<dyn SnapshotControl>,
}

impl DefaultBackupService {
    #[must_use]
    pub(crate) fn new(
        repository: Arc<dyn BackupRepository>,
        object_store: Arc<dyn BackupObjectStorePort>,
        auth: Arc<dyn AuthStore>,
        snapshot: Arc<dyn SnapshotControl>,
        timezone: gateway_core::time::DeploymentTimeZone,
    ) -> Self {
        Self {
            timezone,
            repository,
            object_store,
            auth,
            snapshot,
        }
    }
}

#[async_trait]
impl BackupService for DefaultBackupService {
    async fn load_settings(&self) -> Result<BackupSettings, AdminError> {
        self.repository
            .load_settings()
            .await
            .map_err(|error| map_store_error(error, "backup settings"))
    }

    async fn update_storage(
        &self,
        context: &MutationContext,
        command: UpdateBackupStorageCommand,
    ) -> Result<BackupSettings, AdminError> {
        validate_storage(&command)?;
        let (settings, revision) = self
            .repository
            .update_storage_settings(command, context)
            .await
            .map_err(|error| map_store_error(error, "backup storage"))?;
        super::publish_committed(self.snapshot.as_ref(), revision).await?;
        Ok(settings)
    }

    async fn update_schedule(
        &self,
        context: &MutationContext,
        command: UpdateBackupScheduleCommand,
    ) -> Result<BackupSettings, AdminError> {
        let schedule =
            crate::backup::policy::BackupSchedule::parse(&command.cron_expression, self.timezone)
                .map_err(map_backup_error)?;
        let now = Utc::now();
        backup_expires_at(now, command.retention_days)
            .map_err(|error| AdminError::from(BackupError::RetentionInvalid).with_source(error))?;
        let next_run_at = if command.schedule_enabled {
            Some(schedule.next_after(now).ok_or(BackupError::NoNextRun)?)
        } else {
            None
        };
        self.repository
            .update_schedule_settings(command, next_run_at, context, self.timezone)
            .await
            .map_err(|error| map_store_error(error, "backup schedule"))
    }

    async fn test_connection(
        &self,
        context: &MutationContext,
        storage_revision: u64,
    ) -> Result<ConnectionTestResult, AdminError> {
        let settings = self
            .repository
            .load_settings()
            .await
            .map_err(|error| map_store_error(error, "backup settings"))?;
        if settings.storage_revision != storage_revision {
            return Err(BackupError::StorageChanged.into());
        }
        let Some(config) = BackupStorageConfig::from_settings(&settings) else {
            return Ok(ConnectionTestResult {
                ok: false,
                stage: "putObject",
                code: Some(code::INVALID_CONFIG),
                message: "备份存储配置不完整".to_owned(),
            });
        };
        let result = self
            .object_store
            .test_connection(&config)
            .await
            .map_err(map_backup_error)?;
        if result.ok
            && !self
                .repository
                .record_verification(config.storage_revision, Utc::now())
                .await
                .map_err(|error| map_store_error(error, "backup settings"))?
        {
            return Err(BackupError::StorageChanged.into());
        }
        append_audit(
            self.auth.as_ref(),
            context,
            MutationAuditOperation::BackupConnectionTest,
            "1",
        )
        .await?;
        Ok(result)
    }

    async fn create_backup(
        &self,
        context: &MutationContext,
        expires_in_days: Option<u32>,
    ) -> Result<BackupRecord, AdminError> {
        let settings = self
            .repository
            .load_settings()
            .await
            .map_err(|error| map_store_error(error, "backup settings"))?;
        if !settings.storage_configured() {
            return Err(BackupError::SaveStorageFirst.into());
        }
        if !settings.storage_verified() {
            return Err(BackupError::TestRequired.into());
        }
        let seed = build_backup_seed(
            &settings,
            None,
            Utc::now(),
            expires_in_days.unwrap_or_default(),
        )
        .map_err(map_backup_error)?;
        let record = self
            .repository
            .insert_backup_record(seed, context)
            .await
            .map_err(|error| map_store_error(error, "backup record"))?;
        Ok(record)
    }

    async fn list_records(
        &self,
        query: BackupRecordListQuery,
    ) -> Result<BackupRecordPage, AdminError> {
        self.repository
            .list_backup_records(query)
            .await
            .map_err(|error| map_store_error(error, "backup records"))
    }

    async fn download_url(
        &self,
        context: &MutationContext,
        backup_id: &str,
    ) -> Result<DownloadUrlResult, AdminError> {
        let record = self.require_record(backup_id).await?;
        if record.status != BackupStatus::Completed {
            return Err(BackupError::NotReady.into());
        }
        let settings = self
            .repository
            .load_settings()
            .await
            .map_err(|error| map_store_error(error, "backup settings"))?;
        let Some(config) = BackupStorageConfig::from_settings(&settings) else {
            return Err(BackupError::StorageIncomplete.into());
        };
        let file_name = crate::model::backup::build_download_file_name(backup_id);
        let url = self
            .object_store
            .presigned_download(&config, &record.object_key, &file_name, DOWNLOAD_TTL)
            .await
            .map_err(map_backup_error)?;
        append_audit(
            self.auth.as_ref(),
            context,
            MutationAuditOperation::BackupDownloadUrl,
            backup_id,
        )
        .await?;
        Ok(DownloadUrlResult {
            url,
            file_name,
            expires_in: DOWNLOAD_TTL,
        })
    }

    async fn delete_backup(
        &self,
        context: &MutationContext,
        backup_id: &str,
    ) -> Result<BackupRecord, AdminError> {
        let record = self.require_record(backup_id).await?;
        if !record.status.can_be_deleted() {
            return Err(BackupError::DeleteBlocked.into());
        }
        let now = Utc::now();
        let deleting = self
            .repository
            .transition_to_deleting(backup_id, now, Some(context))
            .await
            .map_err(|error| map_store_error(error, "backup record"))?
            .ok_or(BackupError::Changed)?;
        Ok(deleting)
    }
}

impl DefaultBackupService {
    async fn require_record(&self, backup_id: &str) -> Result<BackupRecord, AdminError> {
        self.repository
            .load_backup_record(backup_id)
            .await
            .map_err(|error| map_store_error(error, "backup record"))?
            .ok_or_else(|| BackupError::NotFound.into())
    }
}

/// 服务端与 CLI 共用的业务归档导出，不依赖内置对象存储或任务仓储
pub struct BackupExporter {
    dump: Arc<dyn DatabaseDumpPort>,
    auth: Arc<dyn AuthStore>,
}

impl BackupExporter {
    #[must_use]
    pub fn new(dump: Arc<dyn DatabaseDumpPort>, auth: Arc<dyn AuthStore>) -> Self {
        Self { dump, auth }
    }

    /// 每次创建新快照，审计成功后才交付内容
    ///
    /// # Errors
    /// 快照、归档或审计失败时返回错误并释放临时文件
    pub async fn create(
        &self,
        context: &MutationContext,
        cancellation: CancellationToken,
    ) -> Result<BackupArchive, AdminError> {
        let archive = self
            .dump
            .export(cancellation)
            .await
            .map_err(map_backup_error)?;
        append_audit(
            self.auth.as_ref(),
            context,
            MutationAuditOperation::BackupArchiveExport,
            &archive.backup_id,
        )
        .await?;
        Ok(archive)
    }
}

async fn append_audit(
    auth: &dyn AuthStore,
    context: &MutationContext,
    operation: MutationAuditOperation,
    entity_ref: &str,
) -> Result<(), AdminError> {
    let event = MutationAuditIntent {
        operation,
        entity_ref,
    }
    .event(context, vec![]);
    auth.append_audit_event(event)
        .await
        .map_err(|error| map_store_error(error, "backup audit"))
}

/// 校验存储配置；空串视为非法，Secret 缺省表示保留旧值
fn validate_storage(command: &UpdateBackupStorageCommand) -> Result<(), AdminError> {
    let endpoint = &command.endpoint;
    if endpoint.is_empty() {
        return Err(BackupError::EndpointRequired.into());
    }
    if !endpoint.starts_with("https://") {
        return Err(BackupError::HttpsRequired.into());
    }
    if endpoint.contains('@') || !valid_field(endpoint, 2048) {
        return Err(BackupError::EndpointInvalid.into());
    }
    if !valid_field(&command.region, 255) {
        return Err(BackupError::RegionInvalid.into());
    }
    if !valid_field(&command.bucket, 255) {
        return Err(BackupError::BucketInvalid.into());
    }
    if !valid_field(&command.access_key_id, 255) {
        return Err(BackupError::KeyIdInvalid.into());
    }
    if command
        .secret_access_key
        .as_ref()
        .is_some_and(|secret| !valid_field(secret.expose_secret(), 512))
    {
        return Err(BackupError::SecretInvalid.into());
    }
    crate::model::backup::normalize_prefix(&command.prefix)
        .map_err(|error| AdminError::from(BackupError::PrefixInvalid).with_source(error))?;
    Ok(())
}

fn valid_field(value: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max && !value.bytes().any(|byte| byte.is_ascii_control())
}

/// 备份任务和基础设施保留原始错误码，管理请求按可公开的失败原因分类
fn map_backup_error(error: BackupFailure) -> AdminError {
    let problem = match error.code() {
        code::INVALID_CONFIG => BackupError::ConfigInvalid,
        code::INVALID_CRON => BackupError::CronInvalid,
        code::RECORD_NOT_FOUND => BackupError::NotFound,
        code::ACTIVE_TASK_CONFLICT => BackupError::AlreadyRunning,
        code::STATE_CONFLICT => BackupError::Changed,
        code::STORAGE_IDENTITY_LOCKED => BackupError::StorageLocked,
        code::STORE_UNAVAILABLE => BackupError::Unavailable,
        _ => BackupError::RequestFailed,
    };
    AdminError::from(problem).with_source(error)
}
