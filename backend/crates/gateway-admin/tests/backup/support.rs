//! 备份测试共享 fixture：内存 fake 端口与辅助函数
//!
//! 用内存 fake 端口驱动编排层，不依赖 MinIO/真实 S3
//! s3.rs / pg_dump.rs 是 SDK 薄适配器，协议正确性交给 aws-sdk / pg_dump 保证
//! 供 backup::task 与 use_case::backup 的测试复用

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use gateway_admin::{
    model::{
        MutationActor, MutationContext, Revision,
        auth::AdminAuditEvent,
        backup::{
            BackupError, BackupObjectMetadata, BackupRecord, BackupRecordListQuery,
            BackupRecordPage, BackupRecordSeed, BackupSettings, BackupStatus,
            BackupStatusTransition, BackupStorageConfig, BackupTriggerKind, ConnectionTestResult,
            UpdateBackupScheduleCommand, UpdateBackupStorageCommand,
        },
    },
    ports::{
        backup::{
            BackupArchive, BackupClaim, BackupObjectStorePort, BackupRepository, DatabaseDumpPort,
            DumpArtifact, DumpRequest, StagedArtifact, StatusTransitionUpdate, UploadObjectRequest,
        },
        store::{AdminStoreError, AdminStoreErrorKind, AdminStoreResult, AuthStore},
    },
};
use secrecy::SecretString;
use sha2::{Digest as _, Sha256};
use tempfile::TempDir;

/// 假归档内容；dump 与上传校验共用同一字节与校验值
pub(crate) const DUMP_CONTENT: &[u8] = b"custom-format-archive-bytes-0123456789";

/// 计算一段内容的 SHA-256 十六进制
pub(crate) fn sha256_hex(content: &[u8]) -> String {
    hex::encode(Sha256::digest(content))
}

/// 返回 32 位十六进制的合法备份记录 id
pub(crate) fn backup_id(suffix: &str) -> String {
    format!("backup_{}", sha256_hex(suffix.as_bytes()))
}

/// 已配置且已通过连接测试的设置快照
pub(crate) fn configured_settings() -> BackupSettings {
    let now = Utc::now();
    BackupSettings {
        storage_revision: 1,
        endpoint: Some("https://s3.example.com".to_owned()),
        region: Some("auto".to_owned()),
        bucket: Some("backup-bucket".to_owned()),
        access_key_id: Some("ak".to_owned()),
        secret_access_key: Some(SecretString::from("sk-value")),
        prefix: Some("codex".to_owned()),
        force_path_style: false,
        schedule_enabled: false,
        cron_expression: None,
        schedule_timezone: None,
        retention_days: 0,
        retention_count: 0,
        next_run_at: None,
        last_verified_at: Some(now),
        updated_at: now,
    }
}

/// 从 seed 构造 queued 记录
pub(crate) fn queued_record(seed: &BackupRecordSeed) -> BackupRecord {
    BackupRecord {
        id: seed.id.clone(),
        trigger_kind: seed.trigger_kind(),
        status: BackupStatus::Queued,
        scheduled_at: seed.scheduled_at,
        object_key: seed.object_key.clone(),
        size_bytes: None,
        sha256: None,
        attempt_count: 0,
        error_code: None,
        error_message: None,
        started_at: None,
        completed_at: None,
        expires_at: seed.expires_at,
        created_at: seed.created_at,
        updated_at: seed.created_at,
    }
}

/// 内存版备份仓储
pub(crate) struct FakeBackupRepository {
    audits: Mutex<Vec<AdminAuditEvent>>,
    settings: Mutex<BackupSettings>,
    settings_unavailable: AtomicBool,
    rotate_before_verification: bool,
    records: Mutex<Vec<BackupRecord>>,
    leases: Mutex<std::collections::HashMap<String, (String, i64)>>,
}

impl FakeBackupRepository {
    pub(crate) fn new(settings: BackupSettings) -> Self {
        Self {
            settings: Mutex::new(settings),
            audits: Mutex::new(Vec::new()),
            settings_unavailable: AtomicBool::new(false),
            rotate_before_verification: false,
            records: Mutex::new(Vec::new()),
            leases: Mutex::default(),
        }
    }

    pub(crate) fn rotating_before_verification(mut self) -> Self {
        self.rotate_before_verification = true;
        self
    }

    pub(crate) fn audit_events(&self) -> Vec<AdminAuditEvent> {
        self.audits.lock().expect("audits").clone()
    }

    pub(crate) fn set_settings_unavailable(&self, unavailable: bool) {
        self.settings_unavailable
            .store(unavailable, Ordering::SeqCst);
    }

    pub(crate) fn expire(&self, id: &str) {
        self.leases.lock().unwrap().remove(id);
    }

    fn claim(&self, owner: &str, deletion: bool, now: DateTime<Utc>) -> Option<BackupClaim> {
        let mut records = self.records.lock().unwrap();
        let mut leases = self.leases.lock().unwrap();
        let record = records.iter_mut().find(|record| {
            !leases.contains_key(&record.id)
                && if deletion {
                    record.status == BackupStatus::Deleting
                } else {
                    record.status.is_active()
                }
        })?;
        if record.status == BackupStatus::Queued {
            record.status = BackupStatus::Dumping;
        }
        record.started_at.get_or_insert(now);
        record.attempt_count += 1;
        record.updated_at = now;
        let generation = i64::from(record.attempt_count);
        leases.insert(record.id.clone(), (owner.to_owned(), generation));
        Some(BackupClaim {
            record: record.clone(),
            owner: owner.to_owned(),
            generation,
            retired_keys: Vec::new(),
        })
    }

    /// 测试辅助：读取当前全部记录
    pub(crate) fn all_records(&self) -> Vec<BackupRecord> {
        self.records.lock().expect("records").clone()
    }

    /// 测试辅助：强制把一条记录标记为指定时间完成的 completed
    pub(crate) fn set_completed(&self, id: &str, completed_at: DateTime<Utc>) {
        let mut records = self.records.lock().expect("records");
        if let Some(record) = records.iter_mut().find(|record| record.id == id) {
            record.status = BackupStatus::Completed;
            record.completed_at = Some(completed_at);
            record.updated_at = Utc::now();
        }
    }

    /// 测试辅助：强制把一条记录迁移到指定状态
    pub(crate) fn force_status(&self, id: &str, status: BackupStatus) {
        let mut records = self.records.lock().expect("records");
        if let Some(record) = records.iter_mut().find(|record| record.id == id) {
            record.status = status;
            if matches!(status, BackupStatus::Completed | BackupStatus::Failed) {
                record.completed_at = Some(Utc::now());
            }
            record.updated_at = Utc::now();
        }
    }
}

#[async_trait]
impl BackupRepository for FakeBackupRepository {
    async fn load_settings(&self) -> AdminStoreResult<BackupSettings> {
        if self.settings_unavailable.load(Ordering::SeqCst) {
            return Err(AdminStoreError::new(
                AdminStoreErrorKind::Unavailable,
                "backup",
                "test store unavailable",
            ));
        }
        Ok(self.settings.lock().expect("settings").clone())
    }

    async fn update_storage_settings(
        &self,
        command: UpdateBackupStorageCommand,
        _context: &MutationContext,
    ) -> AdminStoreResult<(BackupSettings, Revision)> {
        let mut settings = self.settings.lock().expect("settings");
        settings.storage_revision += 1;
        settings.endpoint = Some(command.endpoint);
        settings.region = Some(command.region);
        settings.bucket = Some(command.bucket);
        settings.access_key_id = Some(command.access_key_id);
        if let Some(secret) = command.secret_access_key {
            settings.secret_access_key = Some(secret);
        }
        settings.prefix = Some(command.prefix);
        settings.force_path_style = command.force_path_style;
        settings.last_verified_at = None;
        settings.updated_at = Utc::now();
        let revision = Revision::new(settings.storage_revision).map_err(|_| {
            AdminStoreError::new(AdminStoreErrorKind::Invalid, "backup", "zero revision")
        })?;
        Ok((settings.clone(), revision))
    }

    async fn update_schedule_settings(
        &self,
        command: UpdateBackupScheduleCommand,
        next_run_at: Option<DateTime<Utc>>,
        _context: &MutationContext,
        timezone: gateway_core::time::DeploymentTimeZone,
    ) -> AdminStoreResult<BackupSettings> {
        let mut settings = self.settings.lock().expect("settings");
        settings.schedule_enabled = command.schedule_enabled;
        settings.cron_expression = Some(command.cron_expression);
        settings.schedule_timezone = Some(timezone.name().to_owned());
        settings.retention_days = command.retention_days;
        settings.retention_count = command.retention_count;
        settings.next_run_at = next_run_at;
        settings.updated_at = Utc::now();
        Ok(settings.clone())
    }

    async fn record_verification(
        &self,
        storage_revision: u64,
        at: DateTime<Utc>,
    ) -> AdminStoreResult<bool> {
        let mut settings = self.settings.lock().expect("settings");
        if self.rotate_before_verification {
            settings.storage_revision += 1;
            settings.last_verified_at = None;
        }
        if settings.storage_revision != storage_revision {
            return Ok(false);
        }
        settings.last_verified_at = Some(at);
        Ok(true)
    }

    async fn insert_backup_record(
        &self,
        seed: BackupRecordSeed,
        context: &MutationContext,
    ) -> AdminStoreResult<BackupRecord> {
        if self.settings.lock().expect("settings").storage_revision != seed.storage_revision {
            return Err(AdminStoreError::new(
                AdminStoreErrorKind::StaleRevision,
                "backup",
                "storage revision changed",
            ));
        }
        let mut records = self.records.lock().expect("records");
        if records.iter().any(|record| record.status.is_active()) {
            return Err(AdminStoreError::new(
                AdminStoreErrorKind::Conflict,
                "backup record",
                "an active backup task already exists",
            ));
        }
        let record = queued_record(&seed);
        records.push(record.clone());
        self.audits.lock().expect("audits").push(
            gateway_admin::model::audit::MutationAuditIntent {
                operation: gateway_admin::model::audit::MutationAuditOperation::BackupCreate,
                entity_ref: &record.id,
            }
            .event(context, vec!["status".to_owned()]),
        );
        Ok(record)
    }

    async fn insert_scheduled_record(
        &self,
        seed: BackupRecordSeed,
        next_run_at: Option<DateTime<Utc>>,
        expected_cron: &str,
        expected_timezone: &str,
        expected_next_run_at: Option<DateTime<Utc>>,
        expected_retention_days: u32,
    ) -> AdminStoreResult<bool> {
        let mut settings = self.settings.lock().expect("settings");
        if !settings.schedule_enabled
            || settings.storage_revision != seed.storage_revision
            || settings.retention_days != expected_retention_days
            || settings.cron_expression.as_deref() != Some(expected_cron)
            || settings.schedule_timezone.as_deref() != Some(expected_timezone)
            || settings.next_run_at != expected_next_run_at
        {
            return Ok(false);
        }
        settings.next_run_at = next_run_at;
        let mut records = self.records.lock().expect("records");
        if records.iter().any(|record| record.status.is_active())
            || records.iter().any(|record| {
                record.trigger_kind == BackupTriggerKind::Scheduled
                    && record.scheduled_at == seed.scheduled_at
            })
        {
            return Ok(false);
        }
        records.push(queued_record(&seed));
        Ok(true)
    }

    async fn list_backup_records(
        &self,
        query: BackupRecordListQuery,
    ) -> AdminStoreResult<BackupRecordPage> {
        let records = self.records.lock().expect("records");
        let mut items = records
            .iter()
            .filter(|record| {
                query.status.is_none_or(|status| record.status == status)
                    && query
                        .trigger
                        .is_none_or(|trigger| record.trigger_kind == trigger)
            })
            .cloned()
            .collect::<Vec<_>>();
        items.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| b.id.cmp(&a.id))
        });
        let total = items.len() as u64;
        let offset =
            (u64::from(query.page.saturating_sub(1)) * u64::from(query.page_size.get())) as usize;
        let limit = usize::from(query.page_size.get());
        items = items.into_iter().skip(offset).take(limit).collect();
        Ok(BackupRecordPage {
            items,
            total,
            page: query.page,
            page_size: query.page_size,
        })
    }

    async fn load_backup_record(&self, id: &str) -> AdminStoreResult<Option<BackupRecord>> {
        Ok(self
            .records
            .lock()
            .expect("records")
            .iter()
            .find(|record| record.id == id)
            .cloned())
    }

    async fn list_expired_records(
        &self,
        now: DateTime<Utc>,
        limit: u32,
    ) -> AdminStoreResult<Vec<BackupRecord>> {
        Ok(self
            .records
            .lock()
            .expect("records")
            .iter()
            .filter(|record| {
                record
                    .expires_at
                    .is_some_and(|expires_at| expires_at <= now)
                    && matches!(
                        record.status,
                        BackupStatus::Completed | BackupStatus::Failed
                    )
            })
            .take(limit as usize)
            .cloned()
            .collect())
    }

    async fn claim_backup(
        &self,
        owner: &str,
        now: DateTime<Utc>,
    ) -> AdminStoreResult<Option<BackupClaim>> {
        Ok(self.claim(owner, false, now))
    }

    async fn claim_deletion(&self, owner: &str) -> AdminStoreResult<Option<BackupClaim>> {
        Ok(self.claim(owner, true, Utc::now()))
    }

    async fn renew_claim(&self, claim: &BackupClaim) -> AdminStoreResult<bool> {
        Ok(self.leases.lock().unwrap().get(&claim.record.id)
            == Some(&(claim.owner.clone(), claim.generation)))
    }

    async fn transition_status(
        &self,
        claim: &BackupClaim,
        transition: BackupStatusTransition,
        update: StatusTransitionUpdate,
        now: DateTime<Utc>,
    ) -> AdminStoreResult<Option<BackupRecord>> {
        if !self.renew_claim(claim).await? {
            return Ok(None);
        }
        let id = &claim.record.id;
        let mut records = self.records.lock().expect("records");
        let Some(record) = records
            .iter_mut()
            .find(|record| &record.id == id && record.status == transition.from())
        else {
            return Ok(None);
        };
        record.status = transition.to();
        if record.status.can_be_deleted() {
            self.expire(id);
        }
        if record.status == BackupStatus::Uploading {
            record.object_key = claim.upload_key();
        }
        if record.status == BackupStatus::Dumping {
            record.size_bytes = None;
            record.sha256 = None;
        }
        if let Some(size) = update.size_bytes {
            record.size_bytes = Some(size);
        }
        if let Some(sha256) = update.sha256 {
            record.sha256 = Some(sha256);
        }
        if let Some(code) = update.error_code {
            record.error_code = Some(code);
        }
        if let Some(message) = update.error_message {
            record.error_message = Some(message);
        }
        record.completed_at = update.completed_at.or_else(|| {
            matches!(
                transition.to(),
                BackupStatus::Completed | BackupStatus::Failed
            )
            .then_some(now)
        });
        record.updated_at = now;
        Ok(Some(record.clone()))
    }

    async fn transition_to_deleting(
        &self,
        id: &str,
        now: DateTime<Utc>,
        context: Option<&MutationContext>,
    ) -> AdminStoreResult<Option<BackupRecord>> {
        let mut records = self.records.lock().expect("records");
        let Some(record) = records
            .iter_mut()
            .find(|record| record.id == id && record.status.can_be_deleted())
        else {
            return Ok(None);
        };
        record.status = BackupStatus::Deleting;
        record.updated_at = now;
        if let Some(context) = context {
            self.audits.lock().expect("audits").push(
                gateway_admin::model::audit::MutationAuditIntent {
                    operation: gateway_admin::model::audit::MutationAuditOperation::BackupDelete,
                    entity_ref: id,
                }
                .event(context, vec!["status".to_owned()]),
            );
        }
        Ok(Some(record.clone()))
    }

    async fn delete_record(&self, claim: &BackupClaim) -> AdminStoreResult<bool> {
        if !self.renew_claim(claim).await? {
            return Ok(false);
        }
        let mut records = self.records.lock().expect("records");
        records.retain(|record| record.id != claim.record.id);
        Ok(true)
    }

    async fn advance_schedule_cursor(
        &self,
        next_run_at: DateTime<Utc>,
        expected_cron: &str,
        expected_timezone: Option<&str>,
        expected_next_run_at: Option<DateTime<Utc>>,
        timezone: &str,
    ) -> AdminStoreResult<bool> {
        let mut settings = self.settings.lock().expect("settings");
        if !settings.schedule_enabled
            || settings.cron_expression.as_deref() != Some(expected_cron)
            || settings.schedule_timezone.as_deref() != expected_timezone
            || settings.next_run_at != expected_next_run_at
        {
            return Ok(false);
        }
        settings.next_run_at = Some(next_run_at);
        settings.schedule_timezone = Some(timezone.to_owned());
        Ok(true)
    }

    async fn list_scheduled_completed_desc(
        &self,
        offset: u64,
        limit: u32,
    ) -> AdminStoreResult<Vec<BackupRecord>> {
        let mut records = self
            .records
            .lock()
            .expect("records")
            .iter()
            .filter(|record| {
                record.trigger_kind == BackupTriggerKind::Scheduled
                    && record.status == BackupStatus::Completed
            })
            .cloned()
            .collect::<Vec<_>>();
        records.sort_by(|a, b| {
            b.completed_at
                .cmp(&a.completed_at)
                .then_with(|| b.id.cmp(&a.id))
        });
        Ok(records
            .into_iter()
            .skip(usize::try_from(offset).unwrap_or(usize::MAX))
            .take(limit as usize)
            .collect())
    }
}

/// 假 `pg_dump` 端口：把固定内容写入临时文件作为归档；可注入失败
pub(crate) struct FakeDumpPort {
    dir: TempDir,
    fail_dump: bool,
}

impl FakeDumpPort {
    pub(crate) fn new() -> Self {
        Self {
            dir: tempfile::tempdir().expect("temp dir"),
            fail_dump: false,
        }
    }

    /// 让下一次 `dump` 返回 `backup.pg_dump_failed`
    pub(crate) fn fail_next_dump(mut self) -> Self {
        self.fail_dump = true;
        self
    }

    fn check(
        &self,
        cancellation: &gateway_core::lifecycle::CancellationToken,
    ) -> Result<(), BackupError> {
        if self.fail_dump {
            return Err(gateway_admin::model::backup::BackupError::new(
                gateway_admin::model::backup::code::PG_DUMP_FAILED,
                "pg_dump failed".to_owned(),
            ));
        }
        if cancellation.is_cancelled() {
            return Err(gateway_admin::model::backup::BackupError::new(
                gateway_admin::model::backup::code::CANCELLED,
                "cancelled".to_owned(),
            ));
        }
        Ok(())
    }

    fn artifact(&self, backup_id: &str) -> DumpArtifact {
        let path = self.dir.path().join(format!("{backup_id}.dump"));
        std::fs::write(&path, DUMP_CONTENT).expect("write artifact");
        DumpArtifact {
            path,
            size_bytes: DUMP_CONTENT.len() as u64,
            sha256: sha256_hex(DUMP_CONTENT),
        }
    }
}

#[async_trait]
impl DatabaseDumpPort for FakeDumpPort {
    async fn export(
        &self,
        cancellation: gateway_core::lifecycle::CancellationToken,
    ) -> Result<BackupArchive, BackupError> {
        self.check(&cancellation)?;
        Ok(BackupArchive {
            backup_id: gateway_admin::model::backup::new_backup_id(),
            size_bytes: DUMP_CONTENT.len() as u64,
            sha256: sha256_hex(DUMP_CONTENT),
            reader: Box::new(DUMP_CONTENT),
        })
    }

    async fn dump(&self, request: DumpRequest) -> Result<DumpArtifact, BackupError> {
        self.check(&request.cancellation)?;
        Ok(self.artifact(&request.staging_id))
    }

    async fn inspect_staging(
        &self,
        backup_id: &str,
    ) -> Result<Option<StagedArtifact>, gateway_admin::model::backup::BackupError> {
        let path = self.dir.path().join(format!("{backup_id}.dump"));
        if !path.exists() {
            return Ok(None);
        }
        Ok(Some(StagedArtifact {
            path,
            size_bytes: DUMP_CONTENT.len() as u64,
            sha256: sha256_hex(DUMP_CONTENT),
        }))
    }

    async fn cleanup_staging(
        &self,
        backup_id: &str,
    ) -> Result<(), gateway_admin::model::backup::BackupError> {
        match std::fs::remove_file(self.dir.path().join(format!("{backup_id}.dump"))) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(gateway_admin::model::backup::BackupError::new(
                gateway_admin::model::backup::code::PG_DUMP_FAILED,
                "cleanup failed".to_owned(),
            )),
        }
    }
}

/// 内存版对象存储：把上传内容按 key 保存并支持 Head/Delete/预签名
pub(crate) struct FakeObjectStore {
    pub(crate) objects: Mutex<std::collections::HashMap<String, Vec<u8>>>,
    upload_error: Option<BackupError>,
    head_error: Option<BackupError>,
    delete_error: Option<BackupError>,
    connection_error: Option<BackupError>,
}

impl FakeObjectStore {
    pub(crate) fn new() -> Self {
        Self {
            objects: Mutex::new(std::collections::HashMap::new()),
            upload_error: None,
            head_error: None,
            delete_error: None,
            connection_error: None,
        }
    }

    /// 让上传返回指定的脱敏 S3 错误
    pub(crate) fn fail_upload(mut self, code: &'static str, message: impl Into<String>) -> Self {
        self.upload_error = Some(BackupError::new(code, message.into()));
        self
    }

    pub(crate) fn fail_head(mut self, code: &'static str) -> Self {
        self.head_error = Some(BackupError::new(code, "HEAD failed".into()));
        self
    }

    pub(crate) fn fail_delete(mut self, code: &'static str) -> Self {
        self.delete_error = Some(BackupError::new(code, "DELETE failed".into()));
        self
    }

    pub(crate) fn fail_connection(mut self, code: &'static str) -> Self {
        self.connection_error = Some(BackupError::new(code, "DELETE failed".into()));
        self
    }

    pub(crate) fn object(&self, key: &str) -> Option<Vec<u8>> {
        self.objects.lock().expect("objects").get(key).cloned()
    }
}

#[async_trait]
impl BackupObjectStorePort for FakeObjectStore {
    async fn test_connection(
        &self,
        _config: &BackupStorageConfig,
    ) -> Result<ConnectionTestResult, gateway_admin::model::backup::BackupError> {
        if let Some(error) = &self.connection_error {
            return Ok(ConnectionTestResult {
                ok: false,
                stage: "deleteObject",
                code: Some(error.code()),
                message: error.message().into(),
            });
        }
        Ok(ConnectionTestResult {
            ok: true,
            stage: "deleteObject",
            code: None,
            message: "连接测试成功".to_owned(),
        })
    }

    async fn upload_file(
        &self,
        _config: &BackupStorageConfig,
        request: UploadObjectRequest,
    ) -> Result<(), gateway_admin::model::backup::BackupError> {
        if let Some(error) = &self.upload_error {
            return Err(error.clone());
        }
        let content = std::fs::read(&request.source).map_err(|_| {
            gateway_admin::model::backup::BackupError::new(
                gateway_admin::model::backup::code::S3_UPLOAD_FAILED,
                "read source".to_owned(),
            )
        })?;
        self.objects
            .lock()
            .expect("objects")
            .insert(request.object_key, content);
        Ok(())
    }

    async fn head_object(
        &self,
        _config: &BackupStorageConfig,
        object_key: &str,
    ) -> Result<Option<BackupObjectMetadata>, gateway_admin::model::backup::BackupError> {
        if let Some(error) = &self.head_error {
            return Err(error.clone());
        }
        let Some(content) = self.object(object_key) else {
            return Ok(None);
        };
        Ok(Some(BackupObjectMetadata::new(
            object_key
                .rsplit("codex-proxy-rs_")
                .next()
                .unwrap()
                .split("_g")
                .next()
                .unwrap()
                .to_owned(),
            sha256_hex(&content),
            Utc::now(),
            content.len() as u64,
        )))
    }

    async fn delete_object(
        &self,
        _config: &BackupStorageConfig,
        object_key: &str,
    ) -> Result<(), gateway_admin::model::backup::BackupError> {
        if let Some(error) = &self.delete_error {
            return Err(error.clone());
        }
        self.objects.lock().expect("objects").remove(object_key);
        Ok(())
    }

    async fn presigned_download(
        &self,
        _config: &BackupStorageConfig,
        object_key: &str,
        _file_name: &str,
        _ttl: std::time::Duration,
    ) -> Result<String, gateway_admin::model::backup::BackupError> {
        Ok(format!("https://presigned.example.com/{object_key}"))
    }
}

/// 记录审计事件的假 AuthStore
pub(crate) struct FakeAuthStore {
    audit: Mutex<Vec<AdminAuditEvent>>,
}

impl FakeAuthStore {
    pub(crate) fn new() -> Self {
        Self {
            audit: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn audit_actions(&self) -> Vec<String> {
        self.audit
            .lock()
            .expect("audit")
            .iter()
            .map(|event| event.action.clone())
            .collect()
    }
}

#[async_trait]
impl AuthStore for FakeAuthStore {
    async fn load_password_hash(&self, _admin_user_id: &str) -> AdminStoreResult<Option<String>> {
        Ok(None)
    }
    async fn change_password(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: gateway_admin::model::auth::AdminAuditEvent,
    ) -> AdminStoreResult<bool> {
        Ok(false)
    }

    async fn create_password_hash_if_absent(
        &self,
        _admin_user_id: &str,
        _password_hash: &str,
    ) -> AdminStoreResult<bool> {
        Ok(true)
    }
    async fn load_admin_api_key(
        &self,
    ) -> AdminStoreResult<Option<gateway_admin::model::settings::AdminApiKey>> {
        Ok(None)
    }
    async fn load_session(
        &self,
        _session_id: &str,
    ) -> AdminStoreResult<Option<gateway_admin::model::auth::AuthSession>> {
        Ok(None)
    }
    async fn store_session(
        &self,
        _session_id: &str,
        _session: &gateway_admin::model::auth::AuthSession,
    ) -> AdminStoreResult<()> {
        Ok(())
    }
    async fn compare_exchange_session(
        &self,
        _: &str,
        _: &gateway_admin::model::auth::AuthSession,
        _: Option<&gateway_admin::model::auth::AuthSession>,
    ) -> AdminStoreResult<Option<gateway_admin::model::auth::AuthSession>> {
        Ok(None)
    }

    async fn delete_session(
        &self,
        _session_id: &str,
    ) -> AdminStoreResult<Option<gateway_admin::model::auth::AuthSession>> {
        Ok(None)
    }
    async fn client_key_enabled(
        &self,
        _: &gateway_core::policy::ClientApiKeyId,
    ) -> AdminStoreResult<bool> {
        Ok(false)
    }

    async fn consume_login_attempt(
        &self,
        _: std::net::IpAddr,
        _: u32,
        _: u32,
        _: std::time::Duration,
    ) -> AdminStoreResult<Option<std::time::Duration>> {
        Ok(None)
    }

    async fn append_audit_event(&self, event: AdminAuditEvent) -> AdminStoreResult<()> {
        self.audit.lock().expect("audit").push(event);
        Ok(())
    }
}

/// 系统发起者上下文
pub(crate) fn system_context() -> MutationContext {
    MutationContext {
        actor: MutationActor::System,
        request_id: "backup-runtime-test".to_owned(),
    }
}
