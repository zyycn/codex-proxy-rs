//! 备份配置、手动创建、下载与删除用例

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use gateway_core::runtime::SnapshotControl;
use secrecy::ExposeSecret as _;

use crate::model::{
    AdminError, AdminErrorKind, MutationContext,
    audit::{MutationAuditIntent, MutationAuditOperation},
    backup::{
        BackupBackend, BackupError, BackupRecord, BackupRecordListQuery, BackupRecordPage,
        BackupSettings, BackupStatus, BackupStorageBackend, BackupStorageConfig,
        ConnectionTestResult, DownloadUrlResult, UpdateBackupScheduleCommand,
        UpdateBackupStorageCommand, backup_expires_at, build_backup_seed, code, normalize_prefix,
    },
};
use crate::ports::{
    backup::{BackupObjectStorePort, BackupRepository},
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
        let command = parse_storage(command)?;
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
        backup_expires_at(now, command.retention_days).map_err(map_backup_error)?;
        let next_run_at = if command.schedule_enabled {
            Some(
                schedule
                    .next_after(now)
                    .ok_or_else(|| AdminError::bad_request("无法从计划推导下次执行时间"))?,
            )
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
        let stale = || AdminError::conflict("备份存储配置已更改，请刷新后重新测试");
        if settings.storage_revision != storage_revision {
            return Err(stale());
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
            return Err(stale());
        }
        self.append_audit(
            context,
            match settings.storage_backend {
                BackupStorageBackend::S3 => MutationAuditOperation::BackupConnectionTest,
                BackupStorageBackend::Gcs => MutationAuditOperation::BackupGcsConnectionTest,
            },
            "1",
            vec![],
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
            return Err(AdminError::bad_request("请先补全并保存备份存储配置"));
        }
        if !settings.storage_verified() {
            return Err(AdminError::bad_request("请先通过备份存储连接测试"));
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
            return Err(AdminError::conflict("只能下载已完成的备份"));
        }
        let settings = self
            .repository
            .load_settings()
            .await
            .map_err(|error| map_store_error(error, "backup settings"))?;
        let Some(config) = BackupStorageConfig::from_settings(&settings) else {
            return Err(AdminError::bad_request("备份存储配置不完整"));
        };
        let file_name = crate::model::backup::build_download_file_name(backup_id);
        let url = self
            .object_store
            .presigned_download(&config, &record.object_key, &file_name, DOWNLOAD_TTL)
            .await
            .map_err(map_backup_error)?;
        self.append_audit(
            context,
            MutationAuditOperation::BackupDownloadUrl,
            backup_id,
            vec![],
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
            return Err(AdminError::conflict("只能删除已完成或失败的备份"));
        }
        let now = Utc::now();
        let deleting = self
            .repository
            .transition_to_deleting(backup_id, now, Some(context))
            .await
            .map_err(|error| map_store_error(error, "backup record"))?
            .ok_or_else(|| AdminError::conflict("备份状态已变更，请刷新列表"))?;
        Ok(deleting)
    }
}

impl DefaultBackupService {
    async fn require_record(&self, backup_id: &str) -> Result<BackupRecord, AdminError> {
        self.repository
            .load_backup_record(backup_id)
            .await
            .map_err(|error| map_store_error(error, "backup record"))?
            .ok_or_else(|| AdminError::not_found("备份记录不存在"))
    }

    async fn append_audit(
        &self,
        context: &MutationContext,
        operation: MutationAuditOperation,
        entity_ref: &str,
        changed_fields: Vec<String>,
    ) -> Result<(), AdminError> {
        let event = MutationAuditIntent {
            operation,
            entity_ref,
        }
        .event(context, changed_fields);
        self.auth
            .append_audit_event(event)
            .await
            .map_err(|error| map_store_error(error, "backup audit"))
    }
}

fn parse_storage(
    mut command: UpdateBackupStorageCommand,
) -> Result<UpdateBackupStorageCommand, AdminError> {
    match &command.backend {
        BackupBackend::S3 {
            endpoint,
            region,
            access_key_id,
            secret_access_key,
            ..
        } => {
            validate_endpoint(endpoint)?;
            validate_nonempty("存储区域", region)?;
            validate_nonempty("存储桶名称", &command.bucket)?;
            validate_nonempty("访问密钥 ID", access_key_id)?;
            if let Some(secret) = secret_access_key {
                let value = secret.expose_secret();
                if value.is_empty() {
                    return Err(AdminError::bad_request("访问密钥不能为空"));
                }
                validate_length("访问密钥", value, 512)?;
            }
            normalize_prefix(&command.prefix).map_err(map_backup_error)?;
        }
        BackupBackend::Gcs => {
            validate_gcs_bucket(&command.bucket)?;
            if !command.prefix.is_empty() {
                command.prefix = parse_gcs_prefix(&command.prefix)?;
            }
        }
    }
    Ok(command)
}

fn validate_gcs_bucket(bucket: &str) -> Result<(), AdminError> {
    if !(3..=222).contains(&bucket.len())
        || !bucket.as_bytes()[0].is_ascii_alphanumeric()
        || !bucket.as_bytes()[bucket.len() - 1].is_ascii_alphanumeric()
        || !bucket.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.')
        })
        || bucket
            .split('.')
            .any(|part| part.is_empty() || part.len() > 63)
        || bucket.parse::<std::net::Ipv4Addr>().is_ok()
        || bucket.starts_with("goog")
        || bucket.contains("google")
        || bucket.contains("g00gle")
    {
        return Err(AdminError::bad_request(
            "GCS 存储桶名称不合法，请填写桶名，不含 gs:// 或路径",
        ));
    }
    Ok(())
}

fn parse_gcs_prefix(prefix: &str) -> Result<String, AdminError> {
    let prefix = normalize_prefix(prefix).map_err(map_backup_error)?;
    // 对象键限 1024 字节，为日期目录、完整备份 ID 和最大执行代次保留 94 字节
    validate_length("GCS 存储对象前缀", &prefix, 930)?;
    if prefix.split('/').any(|segment| segment == ".")
        || prefix == ".well-known/acme-challenge"
        || prefix.starts_with(".well-known/acme-challenge/")
    {
        return Err(AdminError::bad_request("GCS 存储对象前缀包含不可用的路径"));
    }
    Ok(prefix)
}

fn validate_endpoint(value: &str) -> Result<(), AdminError> {
    if value.is_empty() {
        return Err(AdminError::bad_request("备份存储地址不能为空"));
    }
    if !value.starts_with("https://") {
        return Err(AdminError::bad_request("备份存储地址必须使用 HTTPS"));
    }
    if value.contains('@') || value.bytes().any(|byte| byte.is_ascii_control()) {
        return Err(AdminError::bad_request("备份存储地址格式不合法"));
    }
    validate_length("备份存储地址", value, 2048)
}

fn validate_nonempty(field: &str, value: &str) -> Result<(), AdminError> {
    if value.is_empty() {
        return Err(AdminError::bad_request(format!("{field} 不能为空")));
    }
    validate_length(field, value, 255)
}

fn validate_length(field: &str, value: &str, max: usize) -> Result<(), AdminError> {
    if value.len() > max || value.bytes().any(|byte| byte.is_ascii_control()) {
        return Err(AdminError::bad_request(format!(
            "{field} 超出长度或包含非法字符"
        )));
    }
    Ok(())
}

/// 备份基础设施错误到既有 `AdminErrorKind` 的唯一边界映射
fn map_backup_error(error: BackupError) -> AdminError {
    match error.code() {
        code::INVALID_CONFIG | code::INVALID_CRON => {
            AdminError::bad_request(error.message().to_owned())
        }
        code::RECORD_NOT_FOUND => AdminError::not_found(error.message().to_owned()),
        code::ACTIVE_TASK_CONFLICT | code::STATE_CONFLICT | code::STORAGE_IDENTITY_LOCKED => {
            AdminError::conflict(error.message().to_owned())
        }
        code::STORE_UNAVAILABLE => AdminError::new(AdminErrorKind::Unavailable, "备份服务暂不可用"),
        code::GCS_SIGNING_FAILED => AdminError::bad_gateway(error.message()),
        _ => AdminError::bad_gateway("备份服务请求失败"),
    }
}
