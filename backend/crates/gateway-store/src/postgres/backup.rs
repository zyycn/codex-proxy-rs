//! `backup_settings` 与 `backup_records` 的 PostgreSQL owner
//!
//! 实现 `gateway-admin::ports::backup::BackupRepository`
//! 本模块只执行事务与
//! 条件更新，不决定保留策略或状态机语义

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use gateway_admin::model::audit::MutationAuditOperation;
use secrecy::{ExposeSecret, SecretString};
use sqlx::{Acquire as _, PgPool, Postgres, Row as _, Transaction};

use gateway_admin::model::backup::{
    BackupRecord, BackupRecordListQuery, BackupRecordPage, BackupRecordSeed, BackupSettings,
    BackupStatus, BackupStatusTransition, BackupStorageBackend, BackupTriggerKind,
    UpdateBackupScheduleCommand, UpdateBackupStorageCommand,
};
use gateway_admin::model::{MutationContext, Revision as AdminRevision};
use gateway_admin::ports::backup::{
    BACKUP_LEASE_SECONDS, BackupClaim, BackupRepository, StatusTransitionUpdate,
};
use gateway_admin::ports::store::{AdminStoreError, AdminStoreErrorKind, AdminStoreResult};

use crate::{
    StoreError, StoreResult,
    postgres::{
        admin_security_audit::AdminAuditEvent,
        runtime_settings::bump_config_revision_in_transaction,
    },
};

/// `backup_records` 的最大分页大小
const BACKUP_PAGE_LIMIT: u32 = 200;

/// 备份任务/配置仓储
#[derive(Clone)]
pub struct PgBackupRepository {
    pool: PgPool,
}

impl PgBackupRepository {
    /// 包装连接池
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    async fn claim(
        &self,
        owner: &str,
        deletion: bool,
        now: DateTime<Utc>,
    ) -> AdminStoreResult<Option<BackupClaim>> {
        let row = sqlx::query(
            "with candidate as (
               select id from backup_records
                where (case when $1 then status='deleting' else status in ('queued','dumping','uploading') end)
                  and (lease_until is null or lease_until <= clock_timestamp())
                order by created_at, id
                limit 1 for update skip locked
             )
             update backup_records br
                set status = case when br.status='queued' then 'dumping' else br.status end,
                    started_at = coalesce(br.started_at, greatest($2,br.created_at)),
                    updated_at = greatest($2,br.updated_at),
                    attempt_count = br.attempt_count + case when $1 then 0 else 1 end,
                    execution_generation = br.execution_generation + 1,
                    lease_owner = $3, lease_until = clock_timestamp() + $4 * interval '1 second'
               from candidate where br.id = candidate.id
              returning br.*",
        )
        .bind(deletion)
        .bind(now)
        .bind(owner)
        .bind(BACKUP_LEASE_SECONDS)
        .fetch_optional(&self.pool)
        .await
        .map_err(|source| store_unavailable("claim backup task").with_source(source))?;
        row.map(|row| {
            Ok(BackupClaim {
                record: backup_record_from_row(&row)?,
                owner: owner.to_owned(),
                generation: row
                    .try_get("execution_generation")
                    .map_err(|source| store_invalid("backup generation").with_source(source))?,
                retired_keys: row
                    .try_get("retired_keys")
                    .map_err(|source| store_invalid("backup keys").with_source(source))?,
            })
        })
        .transpose()
    }
}

#[async_trait]
impl BackupRepository for PgBackupRepository {
    async fn load_settings(&self) -> AdminStoreResult<BackupSettings> {
        load_backup_settings(&self.pool).await
    }

    async fn update_storage_settings(
        &self,
        command: UpdateBackupStorageCommand,
        context: &MutationContext,
    ) -> AdminStoreResult<(BackupSettings, AdminRevision)> {
        let mut transaction = self.pool.begin().await.map_err(|source| {
            store_unavailable("begin backup storage update").with_source(source)
        })?;
        let result: AdminStoreResult<_> = async {
            let current = lock_settings_in_transaction(&mut transaction).await?;
            require_storage_revision(&current, command.storage_revision)?;
            let mut proposed = current.clone();
            proposed.apply_storage_update(command);
            if !proposed.storage_configured() {
                return Err(store_invalid("missing backup storage secret"));
            }
            let mut changed = storage_changed_fields(&current, &proposed);
            if changed.is_empty() {
                let revision: i64 =
                    sqlx::query_scalar("select config_revision from runtime_settings where id = 1")
                        .fetch_one(&mut *transaction)
                        .await
                        .map_err(|source| {
                            store_unavailable("load unchanged backup revision").with_source(source)
                        })?;
                let revision = AdminRevision::new(
                    u64::try_from(revision)
                        .map_err(|source| store_invalid("config revision").with_source(source))?,
                )
                .map_err(|source| store_invalid("config revision").with_source(source))?;
                return Ok((current, revision));
            }
            ensure_storage_identity_stable(&current, &proposed, &mut transaction).await?;

            let secret = proposed
                .secret_access_key
                .as_ref()
                .map(ExposeSecret::expose_secret);
            sqlx::query(
                "update backup_settings
                    set endpoint = $1,
                        region = $2,
                        bucket = $3,
                        access_key_id = $4,
                        secret_access_key = $5,
                        prefix = $6,
                        force_path_style = $7,
                        storage_backend = $8,
                        storage_revision = storage_revision + 1,
                        last_verified_at = null,
                        schedule_enabled = false,
                        next_run_at = null,
                        updated_at = now()
                  where id = 1",
            )
            .bind(&proposed.endpoint)
            .bind(&proposed.region)
            .bind(&proposed.bucket)
            .bind(&proposed.access_key_id)
            .bind(secret)
            .bind(&proposed.prefix)
            .bind(proposed.force_path_style)
            .bind(proposed.storage_backend.as_str())
            .execute(&mut *transaction)
            .await
            .map_err(|source| store_unavailable("update backup storage").with_source(source))?;

            let store_revision = bump_config_revision_in_transaction(&mut transaction)
                .await
                .map_err(map_admin_error)?;
            let revision = admin_revision(store_revision)?;
            if current.last_verified_at.is_some() {
                changed.push("last_verified_at".to_owned());
            }
            if current.schedule_enabled {
                changed.push("schedule_enabled".to_owned());
                changed.push("next_run_at".to_owned());
            }
            let audit = crate::mutation_audit(
                context,
                match proposed.storage_backend {
                    BackupStorageBackend::S3 => MutationAuditOperation::BackupStorageUpdate,
                    BackupStorageBackend::Gcs => MutationAuditOperation::BackupGcsStorageUpdate,
                },
                "1",
                changed,
            );
            append_audit_in_transaction(&mut transaction, audit, Some(revision))
                .await
                .map_err(map_admin_error)?;

            let settings = load_settings_in_transaction(&mut transaction).await?;
            Ok((settings, revision))
        }
        .await;
        match result {
            Ok(result) => {
                transaction.commit().await.map_err(|source| {
                    store_unavailable("commit backup storage update").with_source(source)
                })?;
                Ok(result)
            }
            Err(error) => {
                let error = match transaction.rollback().await {
                    Ok(()) => error,
                    Err(cleanup) => error.with_cleanup(cleanup),
                };
                Err(error)
            }
        }
    }

    async fn update_schedule_settings(
        &self,
        command: UpdateBackupScheduleCommand,
        next_run_at: Option<DateTime<Utc>>,
        context: &MutationContext,
        timezone: gateway_core::time::DeploymentTimeZone,
    ) -> AdminStoreResult<BackupSettings> {
        let mut transaction = self.pool.begin().await.map_err(|source| {
            store_unavailable("begin backup schedule update").with_source(source)
        })?;
        let result = async {
            if command.schedule_enabled {
                let current = lock_settings_in_transaction(&mut transaction).await?;
                require_storage_revision(&current, command.storage_revision)?;
                if !current.storage_verified() {
                    return Err(AdminStoreError::new(
                        AdminStoreErrorKind::Conflict,
                        "backup storage",
                        "storage has not been verified",
                    ));
                }
            }
            sqlx::query(
                "update backup_settings
                    set schedule_enabled = $1,
                        cron_expression = $2,
                        schedule_timezone = $3,
                        retention_days = $4,
                        retention_count = $5,
                        next_run_at = $6,
                        updated_at = now()
                  where id = 1",
            )
            .bind(command.schedule_enabled)
            .bind(&command.cron_expression)
            .bind(timezone.name())
            .bind(i64::from(command.retention_days))
            .bind(i64::from(command.retention_count))
            .bind(next_run_at)
            .execute(&mut *transaction)
            .await
            .map_err(|source| store_unavailable("update backup schedule").with_source(source))?;

            let audit = crate::mutation_audit(
                context,
                MutationAuditOperation::BackupScheduleUpdate,
                "1",
                vec![
                    "schedule_enabled".to_owned(),
                    "cron_expression".to_owned(),
                    "schedule_timezone".to_owned(),
                    "retention_days".to_owned(),
                    "retention_count".to_owned(),
                ],
            );
            append_audit_in_transaction(&mut transaction, audit, None)
                .await
                .map_err(map_admin_error)?;
            load_settings_in_transaction(&mut transaction).await
        }
        .await;
        match result {
            Ok(settings) => {
                transaction.commit().await.map_err(|source| {
                    store_unavailable("commit backup schedule update").with_source(source)
                })?;
                Ok(settings)
            }
            Err(error) => {
                let error = match transaction.rollback().await {
                    Ok(()) => error,
                    Err(cleanup) => error.with_cleanup(cleanup),
                };
                Err(error)
            }
        }
    }

    async fn record_verification(
        &self,
        storage_revision: u64,
        at: DateTime<Utc>,
    ) -> AdminStoreResult<bool> {
        let result = sqlx::query(
            "update backup_settings
                set last_verified_at = $2, updated_at = now()
              where id = 1 and storage_revision = $1",
        )
        .bind(
            i64::try_from(storage_revision)
                .map_err(|source| store_invalid("storage revision").with_source(source))?,
        )
        .bind(at)
        .execute(&self.pool)
        .await
        .map_err(|source| {
            store_unavailable("record backup storage verification").with_source(source)
        })?;
        Ok(result.rows_affected() == 1)
    }

    async fn insert_backup_record(
        &self,
        seed: BackupRecordSeed,
        context: &MutationContext,
    ) -> AdminStoreResult<BackupRecord> {
        let mut transaction = self.pool.begin().await.map_err(|source| {
            store_unavailable("begin backup record insert").with_source(source)
        })?;
        let result: AdminStoreResult<_> = async {
            let current = lock_settings_in_transaction(&mut transaction).await?;
            require_storage_revision(&current, seed.storage_revision)?;
            let record = insert_queued_in_transaction(&mut transaction, &seed).await?;
            let audit = crate::mutation_audit(
                context,
                MutationAuditOperation::BackupCreate,
                &record.id,
                vec!["status".to_owned()],
            );
            append_audit_in_transaction(&mut transaction, audit, None)
                .await
                .map_err(map_admin_error)?;
            Ok(record)
        }
        .await;
        match result {
            Ok(record) => {
                transaction.commit().await.map_err(|source| {
                    store_unavailable("commit backup record insert").with_source(source)
                })?;
                Ok(record)
            }
            Err(error) => {
                let error = match transaction.rollback().await {
                    Ok(()) => error,
                    Err(cleanup) => error.with_cleanup(cleanup),
                };
                Err(error)
            }
        }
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
        let mut transaction =
            self.pool.begin().await.map_err(|source| {
                store_unavailable("begin scheduled insert").with_source(source)
            })?;
        // 先锁定并核对计划，防止配置变更后仍排入旧计划任务
        let advanced = sqlx::query(
            "update backup_settings set next_run_at = $1
             where id = 1 and schedule_enabled and cron_expression = $2
               and schedule_timezone = $3 and next_run_at is not distinct from $4
               and retention_days = $5 and storage_revision = $6",
        )
        .bind(next_run_at)
        .bind(expected_cron)
        .bind(expected_timezone)
        .bind(expected_next_run_at)
        .bind(i64::from(expected_retention_days))
        .bind(
            i64::try_from(seed.storage_revision)
                .map_err(|source| store_invalid("storage revision").with_source(source))?,
        )
        .execute(&mut *transaction)
        .await
        .map_err(|source| store_unavailable("guard scheduled insert").with_source(source))?
        .rows_affected()
            > 0;
        if !advanced {
            transaction.rollback().await.map_err(|source| {
                store_unavailable("rollback stale schedule").with_source(source)
            })?;
            return Ok(false);
        }
        // 唯一约束冲突只跳过本次任务；保存点避免连带撤销游标推进
        let mut insertion = transaction
            .begin()
            .await
            .map_err(|source| store_unavailable("begin scheduled savepoint").with_source(source))?;
        let inserted = match insert_queued_in_transaction(&mut insertion, &seed).await {
            Ok(_) => {
                insertion.commit().await.map_err(|source| {
                    store_unavailable("release scheduled savepoint").with_source(source)
                })?;
                true
            }
            Err(error) if is_active_or_scheduled_conflict(&error) => {
                insertion.rollback().await.map_err(|source| {
                    store_unavailable("rollback scheduled savepoint").with_source(source)
                })?;
                false
            }
            Err(mut error) => {
                if let Err(cleanup) = insertion.rollback().await {
                    error = error.with_cleanup(cleanup);
                }
                if let Err(cleanup) = transaction.rollback().await {
                    error = error.with_cleanup(cleanup);
                }
                return Err(error);
            }
        };
        transaction
            .commit()
            .await
            .map_err(|source| store_unavailable("commit scheduled insert").with_source(source))?;
        Ok(inserted)
    }

    async fn list_backup_records(
        &self,
        query: BackupRecordListQuery,
    ) -> AdminStoreResult<BackupRecordPage> {
        let limit = u32::from(query.page_size.get()).min(BACKUP_PAGE_LIMIT);
        let offset = u64::from(query.page.saturating_sub(1)) * u64::from(limit);

        let status = query.status.map(BackupStatus::as_str);
        let trigger = query.trigger.map(BackupTriggerKind::as_str);

        let total = sqlx::query_scalar::<_, i64>(
            "select count(*) from backup_records
              where ($1::text is null or status = $1)
                and ($2::text is null or trigger_kind = $2)",
        )
        .bind(status)
        .bind(trigger)
        .fetch_one(&self.pool)
        .await
        .map_err(|source| store_unavailable("count backup records").with_source(source))?;

        let rows = sqlx::query(
            "select id, trigger_kind, status, scheduled_at, object_key, size_bytes, sha256,
                    attempt_count, error_code, error_message, started_at, completed_at, expires_at,
                    created_at, updated_at
               from backup_records
              where ($1::text is null or status = $1)
                and ($2::text is null or trigger_kind = $2)
              order by created_at desc, id desc
              limit $3 offset $4",
        )
        .bind(status)
        .bind(trigger)
        .bind(i64::from(limit))
        .bind(
            i64::try_from(offset)
                .map_err(|source| store_invalid("page offset").with_source(source))?,
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|source| store_unavailable("list backup records").with_source(source))?;

        let items = rows
            .iter()
            .map(backup_record_from_row)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(BackupRecordPage {
            items,
            total: u64::try_from(total)
                .map_err(|source| store_invalid("record count").with_source(source))?,
            page: query.page,
            page_size: query.page_size,
        })
    }

    async fn load_backup_record(&self, id: &str) -> AdminStoreResult<Option<BackupRecord>> {
        sqlx::query(
            "select id, trigger_kind, status, scheduled_at, object_key, size_bytes, sha256,
                    attempt_count, error_code, error_message, started_at, completed_at, expires_at,
                    created_at, updated_at
               from backup_records where id = $1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|source| store_unavailable("load backup record").with_source(source))?
        .map(|row| backup_record_from_row(&row))
        .transpose()
    }

    async fn list_expired_records(
        &self,
        now: DateTime<Utc>,
        limit: u32,
    ) -> AdminStoreResult<Vec<BackupRecord>> {
        let limit = limit.clamp(1, 1000);
        let rows = sqlx::query(
            "select id, trigger_kind, status, scheduled_at, object_key, size_bytes, sha256,
                    attempt_count, error_code, error_message, started_at, completed_at, expires_at,
                    created_at, updated_at
               from backup_records
              where expires_at is not null
                and expires_at <= $1
                and status in ('completed', 'failed')
              order by created_at, id
              limit $2",
        )
        .bind(now)
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await
        .map_err(|source| store_unavailable("list expired backups").with_source(source))?;
        rows.iter()
            .map(backup_record_from_row)
            .collect::<Result<Vec<_>, _>>()
    }

    async fn claim_backup(
        &self,
        owner: &str,
        now: DateTime<Utc>,
    ) -> AdminStoreResult<Option<BackupClaim>> {
        self.claim(owner, false, now).await
    }

    async fn claim_deletion(&self, owner: &str) -> AdminStoreResult<Option<BackupClaim>> {
        self.claim(owner, true, Utc::now()).await
    }

    async fn renew_claim(&self, claim: &BackupClaim) -> AdminStoreResult<bool> {
        sqlx::query(
            "update backup_records
                set lease_until = clock_timestamp() + $4 * interval '1 second'
              where id = $1 and lease_owner = $2 and execution_generation = $3
                and lease_until > clock_timestamp()",
        )
        .bind(&claim.record.id)
        .bind(&claim.owner)
        .bind(claim.generation)
        .bind(BACKUP_LEASE_SECONDS)
        .execute(&self.pool)
        .await
        .map(|result| result.rows_affected() == 1)
        .map_err(|source| store_unavailable("renew backup lease").with_source(source))
    }

    async fn transition_status(
        &self,
        claim: &BackupClaim,
        transition: BackupStatusTransition,
        update: StatusTransitionUpdate,
        now: DateTime<Utc>,
    ) -> AdminStoreResult<Option<BackupRecord>> {
        let size_bytes = update
            .size_bytes
            .map(i64::try_from)
            .transpose()
            .map_err(|source| store_invalid("size bytes").with_source(source))?;
        sqlx::query(
            "update backup_records
                set status = $1,
                    size_bytes = case when $1='dumping' then null else coalesce($2, size_bytes) end,
                    sha256 = case when $1='dumping' then null else coalesce($3, sha256) end,
                    retired_keys = case when $1='dumping' then array_append(retired_keys, object_key) else retired_keys end,
                    object_key = case when $1='uploading' then $12 else object_key end,
                    lease_owner = case when $1 in ('completed','failed') then null else lease_owner end,
                    lease_until = case when $1 in ('completed','failed') then null else lease_until end,
                    error_code = coalesce($4, error_code),
                    error_message = coalesce($5, error_message),
                    completed_at = case when $1 in ('completed', 'failed')
                        then greatest(coalesce($6, $7), started_at) else completed_at end,
                    updated_at = greatest($7, updated_at)
              where id = $8 and status = $9
                and lease_owner=$10 and execution_generation=$11 and lease_until > clock_timestamp()
              returning id, trigger_kind, status, scheduled_at, object_key, size_bytes, sha256,
                        attempt_count, error_code, error_message, started_at, completed_at, expires_at,
                        created_at, updated_at",
        )
        .bind(transition.to().as_str())
        .bind(size_bytes)
        .bind(update.sha256.as_deref())
        .bind(update.error_code.as_deref())
        .bind(update.error_message.as_deref())
        .bind(update.completed_at)
        .bind(now)
        .bind(&claim.record.id)
        .bind(transition.from().as_str())
        .bind(&claim.owner)
        .bind(claim.generation)
        .bind(claim.upload_key())
        .fetch_optional(&self.pool)
        .await
        .map_err(|source| store_unavailable("transition backup task").with_source(source))?
        .map(|row| backup_record_from_row(&row))
        .transpose()
    }

    async fn transition_to_deleting(
        &self,
        id: &str,
        now: DateTime<Utc>,
        context: Option<&MutationContext>,
    ) -> AdminStoreResult<Option<BackupRecord>> {
        let mut transaction = self.pool.begin().await.map_err(|source| {
            store_unavailable("begin backup deletion request").with_source(source)
        })?;
        let result: AdminStoreResult<_> = async {
            let record = sqlx::query(
                "update backup_records
                    set status = 'deleting', updated_at = greatest($1, updated_at)
                  where id = $2 and status in ('completed', 'failed')
                  returning id, trigger_kind, status, scheduled_at, object_key, size_bytes, sha256,
                            attempt_count, error_code, error_message, started_at, completed_at, expires_at,
                            created_at, updated_at",
            )
            .bind(now)
            .bind(id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(|source| store_unavailable("transition backup to deleting").with_source(source))?
            .map(|row| backup_record_from_row(&row))
            .transpose()?;
            if record.is_some() && let Some(context) = context {
                let audit = crate::mutation_audit(
                    context,
                    MutationAuditOperation::BackupDelete,
                    id,
                    vec!["status".to_owned()],
                );
                append_audit_in_transaction(&mut transaction, audit, None)
                    .await
                    .map_err(map_admin_error)?;
            }
            Ok(record)
        }
        .await;
        match result {
            Ok(record) => {
                transaction.commit().await.map_err(|source| {
                    store_unavailable("commit backup deletion request").with_source(source)
                })?;
                Ok(record)
            }
            Err(error) => {
                let error = match transaction.rollback().await {
                    Ok(()) => error,
                    Err(cleanup) => error.with_cleanup(cleanup),
                };
                Err(error)
            }
        }
    }

    async fn delete_record(&self, claim: &BackupClaim) -> AdminStoreResult<bool> {
        sqlx::query(
            "delete from backup_records where id = $1 and status = 'deleting'
                        and lease_owner = $2 and execution_generation = $3
                        and lease_until > clock_timestamp()",
        )
        .bind(&claim.record.id)
        .bind(&claim.owner)
        .bind(claim.generation)
        .execute(&self.pool)
        .await
        .map(|result| result.rows_affected() == 1)
        .map_err(|source| store_unavailable("delete backup record").with_source(source))
    }

    async fn advance_schedule_cursor(
        &self,
        next_run_at: DateTime<Utc>,
        expected_cron: &str,
        expected_timezone: Option<&str>,
        expected_next_run_at: Option<DateTime<Utc>>,
        timezone: &str,
    ) -> AdminStoreResult<bool> {
        let result = sqlx::query(
            "update backup_settings
                set next_run_at = $1, schedule_timezone = $5
              where id = 1
                and schedule_enabled
                and cron_expression = $2
                and schedule_timezone is not distinct from $3
                and next_run_at is not distinct from $4",
        )
        .bind(next_run_at)
        .bind(expected_cron)
        .bind(expected_timezone)
        .bind(expected_next_run_at)
        .bind(timezone)
        .execute(&self.pool)
        .await
        .map_err(|source| {
            store_unavailable("advance backup schedule cursor").with_source(source)
        })?;
        Ok(result.rows_affected() == 1)
    }

    async fn list_scheduled_completed_desc(
        &self,
        offset: u64,
        limit: u32,
    ) -> AdminStoreResult<Vec<BackupRecord>> {
        let limit = limit.clamp(1, 10000);
        let rows = sqlx::query(
            "select id, trigger_kind, status, scheduled_at, object_key, size_bytes, sha256,
                    attempt_count, error_code, error_message, started_at, completed_at, expires_at,
                    created_at, updated_at
               from backup_records
              where trigger_kind = 'scheduled' and status = 'completed'
              order by completed_at desc, id desc
              limit $1 offset $2",
        )
        .bind(i64::from(limit))
        .bind(
            i64::try_from(offset)
                .map_err(|source| store_invalid("page offset").with_source(source))?,
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|source| {
            store_unavailable("list scheduled completed backups").with_source(source)
        })?;
        rows.iter()
            .map(backup_record_from_row)
            .collect::<Result<Vec<_>, _>>()
    }
}

/// Store 内部 Revision → Admin Revision 转换
fn admin_revision(revision: crate::Revision) -> AdminStoreResult<AdminRevision> {
    AdminRevision::new(revision.get()).map_err(|_| {
        AdminStoreError::new(AdminStoreErrorKind::Invalid, "revision", "zero revision")
    })
}

/// 锁定并读取单例配置行
async fn lock_settings_in_transaction(
    transaction: &mut Transaction<'_, Postgres>,
) -> AdminStoreResult<BackupSettings> {
    sqlx::query(
        "select storage_revision, storage_backend, endpoint, region, bucket, access_key_id,
                secret_access_key, prefix, force_path_style, schedule_enabled, cron_expression, schedule_timezone,
                retention_days, retention_count, next_run_at, last_verified_at, updated_at
           from backup_settings where id = 1 for update",
    )
    .fetch_optional(&mut **transaction)
    .await
    .map_err(|source| store_unavailable("lock backup settings").with_source(source))?
    .map(|row| backup_settings_from_row(&row))
    .transpose()?
    .ok_or_else(|| store_not_found("backup settings"))
}

async fn load_settings_in_transaction(
    transaction: &mut Transaction<'_, Postgres>,
) -> AdminStoreResult<BackupSettings> {
    sqlx::query(
        "select storage_revision, storage_backend, endpoint, region, bucket, access_key_id,
                secret_access_key, prefix, force_path_style, schedule_enabled, cron_expression, schedule_timezone,
                retention_days, retention_count, next_run_at, last_verified_at, updated_at
           from backup_settings where id = 1",
    )
    .fetch_optional(&mut **transaction)
    .await
    .map_err(|source| store_unavailable("load backup settings in transaction").with_source(source))?
    .map(|row| backup_settings_from_row(&row))
    .transpose()?
    .ok_or_else(|| store_not_found("backup settings"))
}

async fn load_backup_settings(pool: &PgPool) -> AdminStoreResult<BackupSettings> {
    sqlx::query(
        "select storage_revision, storage_backend, endpoint, region, bucket, access_key_id,
                secret_access_key, prefix, force_path_style, schedule_enabled, cron_expression, schedule_timezone,
                retention_days, retention_count, next_run_at, last_verified_at, updated_at
           from backup_settings where id = 1",
    )
    .fetch_optional(pool)
    .await
    .map_err(|source| store_unavailable("load backup settings").with_source(source))?
    .map(|row| backup_settings_from_row(&row))
    .transpose()?
    .ok_or_else(|| store_not_found("backup settings"))
}

/// 插入 queued 记录；返回记录或唯一约束冲突
async fn insert_queued_in_transaction(
    transaction: &mut Transaction<'_, Postgres>,
    seed: &BackupRecordSeed,
) -> AdminStoreResult<BackupRecord> {
    let row = sqlx::query(
        "insert into backup_records (
           id, trigger_kind, status, scheduled_at, object_key, expires_at, created_at, updated_at
         ) values ($1, $2, 'queued', $3, $4, $5, $6, $6)
         returning id, trigger_kind, status, scheduled_at, object_key, size_bytes, sha256,
                   attempt_count, error_code, error_message, started_at, completed_at, expires_at,
                   created_at, updated_at",
    )
    .bind(&seed.id)
    .bind(seed.trigger_kind().as_str())
    .bind(seed.scheduled_at)
    .bind(&seed.object_key)
    .bind(seed.expires_at)
    .bind(seed.created_at)
    .fetch_one(&mut **transaction)
    .await
    .map_err(map_insert_error)?;
    backup_record_from_row(&row)
}

/// 把唯一约束冲突映射为活跃任务/计划冲突
fn map_insert_error(error: sqlx::Error) -> AdminStoreError {
    match &error {
        sqlx::Error::Database(database_error)
            if database_error.constraint() == Some("backup_records_active_uq") =>
        {
            AdminStoreError::new(
                AdminStoreErrorKind::Conflict,
                "backup record",
                "an active backup task already exists",
            )
        }
        sqlx::Error::Database(database_error)
            if database_error.constraint() == Some("backup_records_scheduled_uq") =>
        {
            AdminStoreError::new(
                AdminStoreErrorKind::Conflict,
                "backup record",
                "a scheduled backup already exists at this time",
            )
        }
        _ => AdminStoreError::new(
            AdminStoreErrorKind::Unavailable,
            "backup record",
            "backup record insert failed",
        ),
    }
}

fn is_active_or_scheduled_conflict(error: &AdminStoreError) -> bool {
    error.kind() == AdminStoreErrorKind::Conflict
}

/// 已有记录时锁定存储后端、桶与 S3 寻址方式
async fn ensure_storage_identity_stable(
    current: &BackupSettings,
    proposed: &BackupSettings,
    transaction: &mut Transaction<'_, Postgres>,
) -> AdminStoreResult<()> {
    let identity_changed = current.storage_backend != proposed.storage_backend
        || current.endpoint != proposed.endpoint
        || current.region != proposed.region
        || current.bucket != proposed.bucket
        || current.force_path_style != proposed.force_path_style;
    if !identity_changed {
        return Ok(());
    }
    let records_exist =
        sqlx::query_scalar::<_, bool>("select exists(select 1 from backup_records)")
            .fetch_one(&mut **transaction)
            .await
            .map_err(|source| {
                store_unavailable("check backup records existence").with_source(source)
            })?;
    if records_exist {
        return Err(AdminStoreError::new(
            AdminStoreErrorKind::Conflict,
            "backup storage",
            "storage identity cannot change while backup records exist",
        ));
    }
    Ok(())
}

fn require_storage_revision(current: &BackupSettings, expected: u64) -> AdminStoreResult<()> {
    if current.storage_revision != expected {
        return Err(AdminStoreError::new(
            AdminStoreErrorKind::StaleRevision,
            "backup storage",
            "storage revision changed",
        ));
    }
    Ok(())
}

fn storage_changed_fields(current: &BackupSettings, proposed: &BackupSettings) -> Vec<String> {
    let mut fields = Vec::new();
    if current.storage_backend != proposed.storage_backend {
        fields.push("storage_backend".to_owned());
    }
    if current.endpoint != proposed.endpoint {
        fields.push("endpoint".to_owned());
    }
    if current.region != proposed.region {
        fields.push("region".to_owned());
    }
    if current.bucket != proposed.bucket {
        fields.push("bucket".to_owned());
    }
    if current.access_key_id != proposed.access_key_id {
        fields.push("access_key_id".to_owned());
    }
    if current
        .secret_access_key
        .as_ref()
        .map(ExposeSecret::expose_secret)
        != proposed
            .secret_access_key
            .as_ref()
            .map(ExposeSecret::expose_secret)
    {
        fields.push("secret_access_key".to_owned());
    }
    if current.prefix != proposed.prefix {
        fields.push("prefix".to_owned());
    }
    if current.force_path_style != proposed.force_path_style {
        fields.push("force_path_style".to_owned());
    }
    fields
}

/// 在同事务追加审计事件；`revision` 为空时不写 config_revision
async fn append_audit_in_transaction(
    transaction: &mut Transaction<'_, Postgres>,
    mut event: AdminAuditEvent,
    revision: Option<AdminRevision>,
) -> StoreResult<()> {
    event.config_revision = revision
        .map(|revision| {
            i64::try_from(revision.get()).map_err(|source| StoreError::InvalidData {
                source: Some(source.into()),
                entity: "backup",
                message: "revision overflow".to_owned(),
            })
        })
        .transpose()?;
    event.validate()?;
    sqlx::query(
        "insert into admin_audit_events (
           id, actor_kind, actor_admin_user_id, actor_ref, admin_request_id,
           action, entity_kind, entity_ref, config_revision, changed_fields, created_at
         ) values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
    )
    .bind(event.id)
    .bind(event.actor_kind.as_str())
    .bind(event.actor_admin_user_id)
    .bind(event.actor_ref)
    .bind(event.admin_request_id)
    .bind(event.action)
    .bind(event.entity_kind)
    .bind(event.entity_ref)
    .bind(event.config_revision)
    .bind(event.changed_fields)
    .bind(event.created_at)
    .execute(&mut **transaction)
    .await
    .map_err(|source| crate::postgres_unavailable("append backup audit event", source))?;
    Ok(())
}

fn backup_record_from_row(row: &sqlx::postgres::PgRow) -> AdminStoreResult<BackupRecord> {
    let size_bytes = decode(row.try_get::<Option<i64>, _>("size_bytes"))?
        .map(u64::try_from)
        .transpose()
        .map_err(|source| store_invalid("size_bytes").with_source(source))?;
    Ok(BackupRecord {
        id: decode(row.try_get("id"))?,
        trigger_kind: BackupTriggerKind::parse(decode(row.try_get::<&str, _>("trigger_kind"))?)
            .ok_or_else(|| store_invalid("trigger_kind"))?,
        status: BackupStatus::parse(decode(row.try_get::<&str, _>("status"))?)
            .ok_or_else(|| store_invalid("status"))?,
        scheduled_at: decode(row.try_get("scheduled_at"))?,
        object_key: decode(row.try_get("object_key"))?,
        size_bytes,
        sha256: decode(row.try_get("sha256"))?,
        attempt_count: u32::try_from(decode(row.try_get::<i32, _>("attempt_count"))?)
            .map_err(|source| store_invalid("attempt_count").with_source(source))?,
        error_code: decode(row.try_get("error_code"))?,
        error_message: decode(row.try_get("error_message"))?,
        started_at: decode(row.try_get("started_at"))?,
        completed_at: decode(row.try_get("completed_at"))?,
        expires_at: decode(row.try_get("expires_at"))?,
        created_at: decode(row.try_get("created_at"))?,
        updated_at: decode(row.try_get("updated_at"))?,
    })
}

fn backup_settings_from_row(row: &sqlx::postgres::PgRow) -> AdminStoreResult<BackupSettings> {
    let storage_revision = u64::try_from(decode(row.try_get::<i64, _>("storage_revision"))?)
        .map_err(|source| store_invalid("storage_revision").with_source(source))?;
    let secret = decode(row.try_get::<Option<String>, _>("secret_access_key"))?;
    Ok(BackupSettings {
        storage_revision,
        storage_backend: BackupStorageBackend::parse(decode(
            row.try_get::<&str, _>("storage_backend"),
        )?)
        .ok_or_else(|| store_invalid("storage_backend"))?,
        endpoint: decode(row.try_get("endpoint"))?,
        region: decode(row.try_get("region"))?,
        bucket: decode(row.try_get("bucket"))?,
        access_key_id: decode(row.try_get("access_key_id"))?,
        secret_access_key: secret.map(SecretString::from),
        prefix: decode(row.try_get("prefix"))?,
        force_path_style: decode(row.try_get("force_path_style"))?,
        schedule_enabled: decode(row.try_get("schedule_enabled"))?,
        cron_expression: decode(row.try_get("cron_expression"))?,
        schedule_timezone: decode(row.try_get("schedule_timezone"))?,
        retention_days: u32::try_from(decode(row.try_get::<i64, _>("retention_days"))?)
            .map_err(|source| store_invalid("retention_days").with_source(source))?,
        retention_count: u32::try_from(decode(row.try_get::<i64, _>("retention_count"))?)
            .map_err(|source| store_invalid("retention_count").with_source(source))?,
        next_run_at: decode(row.try_get("next_run_at"))?,
        last_verified_at: decode(row.try_get("last_verified_at"))?,
        updated_at: decode(row.try_get("updated_at"))?,
    })
}

/// sqlx 解码错误统一映射为备份 InvalidData
fn decode<T>(result: Result<T, sqlx::Error>) -> AdminStoreResult<T> {
    result.map_err(|_| {
        AdminStoreError::new(
            AdminStoreErrorKind::Invalid,
            "backup",
            "backup record decode failed",
        )
    })
}

/// StoreError → AdminStoreError 的显式映射
fn map_admin_error(error: StoreError) -> AdminStoreError {
    crate::admin_store_error("backup", error)
}

fn store_unavailable(operation: &'static str) -> AdminStoreError {
    AdminStoreError::new(
        AdminStoreErrorKind::Unavailable,
        "backup",
        format!("{operation}: store unavailable"),
    )
}

fn store_not_found(entity: &'static str) -> AdminStoreError {
    AdminStoreError::new(AdminStoreErrorKind::NotFound, entity, "not found")
}

fn store_invalid(message: &'static str) -> AdminStoreError {
    AdminStoreError::new(AdminStoreErrorKind::Invalid, "backup", message)
}
