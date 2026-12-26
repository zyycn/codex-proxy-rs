//! 备份调度、持租执行、远端核验与保留清理

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use gateway_core::{
    lifecycle::CancellationToken,
    task::{
        DaemonRestartPolicy, DaemonTask, WorkerContribution, WorkerDaemonContext, WorkerId,
        WorkerKind, WorkerRegistration, WorkerRunnable, WorkerTaskError,
    },
};
use tracing::{info, warn};

use crate::{
    model::AdminError,
    model::backup::{
        BackupError, BackupObjectMetadata, BackupRecord, BackupSettings, BackupStatus,
        BackupStatusTransition, BackupStorageConfig, build_backup_seed, code,
    },
    ports::backup::{
        BACKUP_LEASE_SECONDS, BackupClaim, BackupObjectStorePort, BackupRepository,
        DatabaseDumpPort, DumpRequest, StatusTransitionUpdate, UploadObjectRequest,
    },
};

impl From<BackupError> for WorkerTaskError {
    fn from(error: BackupError) -> Self {
        WorkerTaskError::safe(error.message()).with_source(error)
    }
}

use super::policy::{BackupSchedule, decide_retention};

const BACKUP_WORKER_OWNER: &str = "backup";

/// 循环间隔：管理员修改 Cron 后该时长内生效；无工作时可取消等待
const BACKUP_LOOP_INTERVAL: Duration = Duration::from_secs(30);
/// 每个循环最多执行的保留删除数量
const RETENTION_BATCH_SIZE: usize = 10;
/// 保留扫描每页读取的 completed 计划备份数量
const RETENTION_PAGE_SIZE: u32 = 1000;
/// 每个循环最多完成的待删除记录数量
const PENDING_DELETION_BATCH: u32 = 20;

/// 备份 Daemon 任务
pub struct BackupTask {
    owner: String,
    timezone: gateway_core::time::DeploymentTimeZone,
    repository: Arc<dyn BackupRepository>,
    dump: Arc<dyn DatabaseDumpPort>,
    object_store: Arc<dyn BackupObjectStorePort>,
}

impl BackupTask {
    /// 组合仓储、导出器与对象存储适配器
    #[must_use]
    pub fn new(
        repository: Arc<dyn BackupRepository>,
        dump: Arc<dyn DatabaseDumpPort>,
        object_store: Arc<dyn BackupObjectStorePort>,
    ) -> Self {
        Self {
            owner: uuid::Uuid::now_v7().to_string(),
            timezone: Default::default(),
            repository,
            dump,
            object_store,
        }
    }

    #[must_use]
    pub fn with_owner(mut self, owner: String) -> Self {
        self.owner = owner;
        self
    }

    #[must_use]
    pub fn with_timezone(mut self, timezone: gateway_core::time::DeploymentTimeZone) -> Self {
        self.timezone = timezone;
        self
    }

    pub(crate) fn into_worker(self) -> Result<WorkerContribution, AdminError> {
        let id = WorkerId::try_new(WorkerKind::Backup, BACKUP_WORKER_OWNER)
            .map_err(|_| AdminError::internal("备份 Worker ID 不合法"))?;
        let restart = DaemonRestartPolicy::try_new(Duration::from_secs(1), Duration::from_secs(60))
            .map_err(|_| AdminError::internal("备份 Worker 重启策略不合法"))?;
        let registration = WorkerRegistration::try_new(
            id,
            WorkerRunnable::Daemon {
                restart,
                task: Box::new(self),
            },
        )
        .map_err(|_| AdminError::internal("备份 Worker 注册信息不合法"))?;
        Ok(WorkerContribution::Registration(registration))
    }
}

impl DaemonTask for BackupTask {
    fn run(&self, context: WorkerDaemonContext) -> BoxFuture<'_, Result<(), WorkerTaskError>> {
        Box::pin(async move { self.run_daemon(context).await })
    }
}

impl BackupTask {
    async fn run_daemon(&self, context: WorkerDaemonContext) -> Result<(), WorkerTaskError> {
        let cancellation = context.cancellation();
        loop {
            if cancellation.is_cancelled() {
                return Ok(());
            }
            self.run_cycle(cancellation).await?;
            context.succeeded();

            tokio::select! {
                _ = cancellation.cancelled() => return Ok(()),
                _ = tokio::time::sleep(BACKUP_LOOP_INTERVAL) => {}
            }
        }
    }

    /// 执行一个周期，推进计划、领取或接管备份、应用保留策略并收尾删除
    ///
    /// 对外暴露以便集成测试逐周期驱动；daemon 循环内部复用
    ///
    /// # Errors
    ///
    /// 仓储或基础设施不可用、任务执行失败时返回 [`WorkerTaskError`]
    pub async fn run_cycle(&self, cancellation: &CancellationToken) -> Result<(), WorkerTaskError> {
        if cancellation.is_cancelled() {
            return Ok(());
        }
        let settings = self.repository.load_settings().await.map_err(repo_error)?;
        // 旧计划可能有无法表示的保留期，调度失败仍应收尾已提交任务，再向 Host 报错
        let schedule_result = self.advance_schedule(settings, Utc::now()).await;
        self.process_next_task(cancellation).await?;
        self.run_retention_batch(Utc::now(), cancellation).await?;
        self.finish_pending_deletions(cancellation).await?;
        schedule_result
    }

    /// 推进到期计划并幂等插入 scheduled 任务
    async fn advance_schedule(
        &self,
        settings: BackupSettings,
        now: DateTime<Utc>,
    ) -> Result<(), WorkerTaskError> {
        if !settings.schedule_enabled {
            return Ok(());
        }
        let cron = settings.cron_expression.as_deref().unwrap_or_default();
        let timezone = self.timezone.name();
        if cron.is_empty() {
            return Ok(());
        }
        let schedule = BackupSchedule::parse(cron, self.timezone).map_err(|source| {
            WorkerTaskError::safe("backup schedule is invalid").with_source(source)
        })?;

        if settings.schedule_timezone.as_deref() != Some(timezone) {
            // 时区切换只初始化未来游标，不把旧时区计划当作应补跑任务
            if let Some(next_run_at) = schedule.next_after(now) {
                self.repository
                    .advance_schedule_cursor(
                        next_run_at,
                        cron,
                        settings.schedule_timezone.as_deref(),
                        settings.next_run_at,
                        timezone,
                    )
                    .await
                    .map_err(repo_error)?;
            }
            return Ok(());
        }
        let due = match settings.next_run_at {
            Some(next_run_at) if next_run_at <= now => true,
            Some(_) => false,
            None => {
                // 刚启用计划但尚无游标：直接初始化
                if let Some(next_run_at) = schedule.next_after(now) {
                    let _ = self
                        .repository
                        .advance_schedule_cursor(
                            next_run_at,
                            cron,
                            Some(timezone),
                            settings.next_run_at,
                            timezone,
                        )
                        .await
                        .map_err(repo_error)?;
                }
                return Ok(());
            }
        };
        if !due {
            return Ok(());
        }

        let scheduled_at = match schedule.last_firing_at_or_before(now) {
            Some(scheduled_at) => scheduled_at,
            None => {
                // 无法从计划推导最近到期时间：推进游标避免反复触发
                if let Some(next_run_at) = schedule.next_after(now) {
                    let _ = self
                        .repository
                        .advance_schedule_cursor(
                            next_run_at,
                            cron,
                            Some(timezone),
                            settings.next_run_at,
                            timezone,
                        )
                        .await
                        .map_err(repo_error)?;
                }
                return Ok(());
            }
        };
        let seed = build_backup_seed(&settings, Some(scheduled_at), now, settings.retention_days)?;
        let inserted = self
            .repository
            .insert_scheduled_record(
                seed,
                schedule.next_after(now),
                cron,
                timezone,
                settings.next_run_at,
                settings.retention_days,
            )
            .await
            .map_err(repo_error)?;
        if inserted {
            info!(scheduled_at = %scheduled_at, "计划备份任务已创建");
        } else {
            warn!(scheduled_at = %scheduled_at, "计划已变化或存在冲突，本轮未创建任务");
        }
        Ok(())
    }

    /// 领取后才可检查远端，过期上传的最终状态由持久摘要与对象元数据共同确定
    async fn process_next_task(
        &self,
        cancellation: &CancellationToken,
    ) -> Result<(), WorkerTaskError> {
        if cancellation.is_cancelled() {
            return Ok(());
        }
        let Some(claim) = self
            .repository
            .claim_backup(&self.owner, Utc::now())
            .await
            .map_err(repo_error)?
        else {
            return Ok(());
        };
        info!(backup_id = %claim.record.id, generation = claim.generation, owner = %claim.owner, "领取备份任务");
        let result = self
            .with_lease(&claim, self.execute_task(&claim, cancellation))
            .await;
        // 只清理本次执行的暂存文件，避免误删接管方的导出
        self.cleanup_staging(&claim.staging_id()).await;
        result
    }

    async fn with_lease(
        &self,
        claim: &BackupClaim,
        work: impl Future<Output = Result<(), WorkerTaskError>>,
    ) -> Result<(), WorkerTaskError> {
        let renew = async {
            let interval = Duration::from_secs(BACKUP_LEASE_SECONDS as u64 / 3);
            loop {
                tokio::time::sleep(interval).await;
                let renewed = tokio::time::timeout(interval, self.repository.renew_claim(claim))
                    .await
                    .map_err(|_| WorkerTaskError::safe("backup lease renewal timed out"))?
                    .map_err(repo_error)?;
                if !renewed {
                    return Err(WorkerTaskError::safe("backup lease lost"));
                }
            }
        };
        tokio::select! {
            biased;
            result = renew => result,
            result = work => result,
        }
    }

    async fn execute_task(
        &self,
        claim: &BackupClaim,
        cancellation: &CancellationToken,
    ) -> Result<(), WorkerTaskError> {
        let settings = self.repository.load_settings().await.map_err(repo_error)?;
        let Some(config) = BackupStorageConfig::from_settings(&settings) else {
            return self
                .fail_task(
                    claim,
                    claim.record.status,
                    code::INVALID_CONFIG,
                    "备份存储配置不完整",
                )
                .await;
        };
        let record = &claim.record;
        if record.status == BackupStatus::Uploading {
            // 查询失败时保留上传中与原摘要，下一持有者继续核对，禁止猜测上传结果
            if self.matches_remote(record, &config).await? {
                return self.complete(claim).await;
            }
            if self
                .repository
                .transition_status(
                    claim,
                    status_transition(BackupStatus::Uploading, BackupStatus::Dumping)?,
                    StatusTransitionUpdate::default(),
                    Utc::now(),
                )
                .await
                .map_err(repo_error)?
                .is_none()
            {
                return Ok(());
            }
            // 在数据库确认弃用旧键后才能清理，清理失败时随删除任务再次收敛
            self.cleanup_retired(&config, &record.object_key).await;
        }
        for key in &claim.retired_keys {
            self.cleanup_retired(&config, key).await;
        }
        if !settings.storage_verified() {
            return self
                .fail_task(
                    claim,
                    BackupStatus::Dumping,
                    code::INVALID_CONFIG,
                    "备份存储配置尚未通过连接测试",
                )
                .await;
        }
        if cancellation.is_cancelled() {
            return Ok(());
        }
        let artifact = match self
            .dump
            .dump(DumpRequest {
                backup_id: record.id.clone(),
                staging_id: claim.staging_id(),
                cancellation: cancellation.clone(),
            })
            .await
        {
            Ok(artifact) => artifact,
            Err(_) if cancellation.is_cancelled() => return Ok(()),
            Err(error) => {
                let (code, message) = classify_dump_error(error);
                return self
                    .fail_task(claim, BackupStatus::Dumping, code, message)
                    .await;
            }
        };
        let update = StatusTransitionUpdate {
            size_bytes: Some(artifact.size_bytes),
            sha256: Some(artifact.sha256.clone()),
            ..Default::default()
        };
        let Some(uploading) = self
            .repository
            .transition_status(
                claim,
                status_transition(BackupStatus::Dumping, BackupStatus::Uploading)?,
                update,
                Utc::now(),
            )
            .await
            .map_err(repo_error)?
        else {
            return Ok(());
        };

        if cancellation.is_cancelled() {
            return Ok(());
        }
        let metadata = BackupObjectMetadata::new(
            record.id.clone(),
            artifact.sha256,
            Utc::now(),
            artifact.size_bytes,
        );
        let upload = self
            .object_store
            .upload_file(
                &config,
                UploadObjectRequest {
                    object_key: uploading.object_key.clone(),
                    source: artifact.path,
                    metadata,
                    cancellation: cancellation.clone(),
                },
            )
            .await;
        if cancellation.is_cancelled() {
            return Ok(());
        }
        // CompleteMultipartUpload 的确认可能丢失，即使上传返回错误也先核对远端
        if self.matches_remote(&uploading, &config).await? {
            return self.complete(claim).await;
        }
        let (code, message) = match upload {
            Err(error) => (
                error.code(),
                format!("上传到对象存储失败：{}", error.message()),
            ),
            Ok(()) => (
                code::REMOTE_VERIFICATION_FAILED,
                "远端对象缺失或与备份摘要不一致".to_owned(),
            ),
        };
        // 先撤销可被接管方采纳的摘要，再清理失败对象，禁止旧执行者删除有效归档
        if self
            .repository
            .transition_status(
                claim,
                status_transition(BackupStatus::Uploading, BackupStatus::Dumping)?,
                StatusTransitionUpdate::default(),
                Utc::now(),
            )
            .await
            .map_err(repo_error)?
            .is_none()
        {
            return Ok(());
        }
        let mut failure = BackupError::new(code, message);
        if let Err(cleanup) = self
            .object_store
            .delete_object(&config, &uploading.object_key)
            .await
        {
            failure =
                failure.with_cleanup_failure("DeleteObject", &cleanup, record.expires_at.is_some());
        }
        self.fail_task(
            claim,
            BackupStatus::Dumping,
            failure.code(),
            failure.message(),
        )
        .await
    }

    async fn cleanup_retired(&self, config: &BackupStorageConfig, key: &str) {
        if let Err(error) = self.object_store.delete_object(config, key).await {
            warn!(
                code = error.code(),
                "清理旧代次对象失败，删除备份时将再次清理"
            );
        }
    }

    async fn matches_remote(
        &self,
        record: &BackupRecord,
        config: &BackupStorageConfig,
    ) -> Result<bool, WorkerTaskError> {
        Ok(self
            .object_store
            .head_object(config, &record.object_key)
            .await?
            .is_some_and(|remote| {
                remote.backup_id == record.id
                    && record.size_bytes == Some(remote.size_bytes)
                    && record.sha256.as_deref() == Some(remote.sha256.as_str())
            }))
    }

    async fn complete(&self, claim: &BackupClaim) -> Result<(), WorkerTaskError> {
        if self
            .repository
            .transition_status(
                claim,
                status_transition(BackupStatus::Uploading, BackupStatus::Completed)?,
                StatusTransitionUpdate::default(),
                Utc::now(),
            )
            .await
            .map_err(repo_error)?
            .is_some()
        {
            info!(backup_id = %claim.record.id, generation = claim.generation, "备份完成");
        }
        Ok(())
    }

    async fn fail_task(
        &self,
        claim: &BackupClaim,
        status: BackupStatus,
        error_code: &'static str,
        message: impl Into<String>,
    ) -> Result<(), WorkerTaskError> {
        let now = Utc::now();
        let update = StatusTransitionUpdate {
            error_code: Some(error_code.to_string()),
            error_message: Some(message.into()),
            completed_at: Some(now),
            ..Default::default()
        };
        if self
            .repository
            .transition_status(
                claim,
                status_transition(status, BackupStatus::Failed)?,
                update,
                now,
            )
            .await
            .map_err(repo_error)?
            .is_some()
        {
            warn!(backup_id = %claim.record.id, generation = claim.generation, error_code, "备份任务失败");
        }
        Ok(())
    }

    async fn cleanup_staging(&self, backup_id: &str) {
        if let Err(error) = self.dump.cleanup_staging(backup_id).await {
            warn!(backup_id, error = %error, "清理备份暂存失败");
        }
    }

    /// 执行一小批到期保留清理：先处理 `expires_at` 已到期的记录，再按天数/份数清理计划备份
    async fn run_retention_batch(
        &self,
        now: DateTime<Utc>,
        cancellation: &CancellationToken,
    ) -> Result<(), WorkerTaskError> {
        let settings = self.repository.load_settings().await.map_err(repo_error)?;

        // 1. expires_at 已到期的记录（手动或计划）无条件进入删除
        let expired = self
            .repository
            .list_expired_records(now, RETENTION_BATCH_SIZE as u32)
            .await
            .map_err(repo_error)?;
        for record in expired {
            if cancellation.is_cancelled() {
                return Ok(());
            }
            self.repository
                .transition_to_deleting(&record.id, now, None)
                .await
                .map_err(repo_error)?;
        }

        // 2. 计划备份按 retentionDays / retentionCount 清理
        if settings.retention_days == 0 && settings.retention_count == 0 {
            return Ok(());
        }
        let mut offset = 0;
        let mut decisions = Vec::new();
        loop {
            if cancellation.is_cancelled() {
                return Ok(());
            }
            let records = self
                .repository
                .list_scheduled_completed_desc(offset, RETENTION_PAGE_SIZE)
                .await
                .map_err(repo_error)?;
            let remaining = RETENTION_BATCH_SIZE - decisions.len();
            decisions.extend(
                decide_retention(
                    settings.retention_days,
                    settings.retention_count,
                    now,
                    offset,
                    &records,
                )
                .into_iter()
                .take(remaining),
            );
            if decisions.len() == RETENTION_BATCH_SIZE
                || records.len() < RETENTION_PAGE_SIZE as usize
            {
                break;
            }
            offset += records.len() as u64;
        }
        // 收齐本批候选后再删除，避免删除前页记录导致后续分页跳过数据
        for decision in decisions {
            if cancellation.is_cancelled() {
                return Ok(());
            }
            self.repository
                .transition_to_deleting(&decision.record_id, now, None)
                .await
                .map_err(repo_error)?;
        }
        Ok(())
    }

    async fn finish_pending_deletions(
        &self,
        cancellation: &CancellationToken,
    ) -> Result<(), WorkerTaskError> {
        for _ in 0..PENDING_DELETION_BATCH {
            if cancellation.is_cancelled() {
                break;
            }
            let Some(claim) = self
                .repository
                .claim_deletion(&self.owner)
                .await
                .map_err(repo_error)?
            else {
                break;
            };
            self.with_lease(&claim, async {
                let settings = self.repository.load_settings().await.map_err(repo_error)?;
                let Some(config) = BackupStorageConfig::from_settings(&settings) else {
                    return Ok(());
                };
                for key in claim.retired_keys.iter().chain([&claim.record.object_key]) {
                    if self.object_store.delete_object(&config, key).await.is_err() {
                        return Ok(());
                    }
                }
                self.repository
                    .delete_record(&claim)
                    .await
                    .map_err(repo_error)?;
                Ok(())
            })
            .await?;
        }
        Ok(())
    }
}

fn classify_dump_error(error: BackupError) -> (&'static str, &'static str) {
    match error.code() {
        code::CANCELLED => (code::CANCELLED, "备份已取消"),
        code::ANALYTICS_NOT_READY => (
            code::ANALYTICS_NOT_READY,
            "用量统计正在重建，请在统计就绪后重试备份",
        ),
        code::STAGING_SPACE_EXHAUSTED => (code::STAGING_SPACE_EXHAUSTED, "暂存磁盘空间不足"),
        _ => (code::PG_DUMP_FAILED, "数据库导出失败"),
    }
}

fn status_transition(
    from: BackupStatus,
    to: BackupStatus,
) -> Result<BackupStatusTransition, WorkerTaskError> {
    BackupStatusTransition::try_new(from, to)
        .ok_or_else(|| WorkerTaskError::safe("backup status transition is invalid"))
}

fn repo_error(error: crate::ports::store::AdminStoreError) -> WorkerTaskError {
    WorkerTaskError::safe("backup store failed").with_source(error)
}
