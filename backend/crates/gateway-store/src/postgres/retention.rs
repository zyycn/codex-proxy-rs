//! PostgreSQL 保留期投影与单批删除适配器

use crate::{admin_store_error, postgres_unavailable};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use gateway_admin::{
    model::retention::{RetentionPolicy, RetentionTarget, retention_cutoff},
    ports::{
        retention::RetentionStore,
        store::{AdminStoreError, AdminStoreErrorKind, AdminStoreResult},
    },
};
use sqlx::{Connection as _, PgPool};
use std::num::NonZeroU32;

#[derive(Clone)]
pub struct PgRetentionRepository {
    pool: PgPool,
    budget: super::ObservabilityQueryBudget,
}

impl PgRetentionRepository {
    #[must_use]
    pub const fn new(pool: PgPool, budget: super::ObservabilityQueryBudget) -> Self {
        Self { pool, budget }
    }
}

#[async_trait]
impl RetentionStore for PgRetentionRepository {
    async fn load_policy(&self) -> AdminStoreResult<RetentionPolicy> {
        let row = sqlx::query_as::<_, (i64, i64, i64)>(
            "select usage_retention_days, ops_event_retention_days, audit_retention_days
             from runtime_settings where id = 1",
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(|source| unavailable("load retention settings", source))?
        .ok_or_else(|| {
            AdminStoreError::new(
                AdminStoreErrorKind::NotFound,
                "retention settings",
                "runtime settings not found",
            )
        })?;
        let to_days = |value| u32::try_from(value).map_err(|_| invalid_policy());
        RetentionPolicy::try_new(to_days(row.0)?, to_days(row.1)?, to_days(row.2)?)
            .map_err(|_| invalid_policy())
    }

    async fn purge_batch(
        &self,
        target: RetentionTarget,
        now: DateTime<Utc>,
        policy: RetentionPolicy,
        limit: NonZeroU32,
    ) -> AdminStoreResult<u64> {
        let (oldest_sql, sql) = match target {
            RetentionTarget::ModelRequests => (
                "select completed_at from model_requests where outcome <> 'running' order by completed_at limit 1",
                "delete from model_requests
                 where ctid in (
                   select ctid from model_requests
                    where outcome <> 'running'
                      and completed_at < $1
                    order by completed_at
                    limit $2
                    for update skip locked
                 )",
            ),
            RetentionTarget::OpsEvents => (
                "select created_at from ops_events where model_request_id is null order by created_at limit 1",
                "delete from ops_events
                 where ctid in (
                   select ctid from ops_events
                    where model_request_id is null
                      and created_at < $1
                    order by created_at
                    limit $2
                    for update skip locked
                 )",
            ),
            RetentionTarget::AdminAuditEvents => (
                "select created_at from admin_audit_events order by created_at limit 1",
                "delete from admin_audit_events
                 where ctid in (
                   select ctid from admin_audit_events
                    where created_at < $1
                    order by created_at
                    limit $2
                    for update skip locked
                 )",
            ),
            RetentionTarget::PluginEndpointAccounts => {
                // 与绑定查询共用数据库时钟，不受宿主时钟偏差和历史保留天数影响
                // 按本批已锁定的行位置直接删除，避免再对绑定表做连接
                let sql = "delete from plugin_endpoint_accounts
                     where ctid = any(array(
                       select ctid from plugin_endpoint_accounts
                        where expires_at <= now()
                        order by expires_at
                        limit $1
                        for update skip locked
                     ))";
                return self.delete_batch(None, sql, limit).await;
            }
        };
        let Some(cutoff) = policy
            .days(target)
            .and_then(|days| retention_cutoff(now, days))
        else {
            return Ok(0);
        };
        self.delete_batch(Some((oldest_sql, cutoff)), sql, limit)
            .await
    }
}

impl PgRetentionRepository {
    async fn delete_batch(
        &self,
        history: Option<(&'static str, DateTime<Utc>)>,
        sql: &'static str,
        limit: NonZeroU32,
    ) -> AdminStoreResult<u64> {
        // 跳过正在写入的父行；级联与投影触发器仍可能等锁，单批需有服务端截止时间
        let mut connection = self
            .budget
            .connection(&self.pool, "delete expired records")
            .await
            .map_err(|error| admin_store_error("retention", error))?;
        let mut transaction = connection
            .begin()
            .await
            .map_err(|source| unavailable("begin retention batch", source))?;
        sqlx::query("set local statement_timeout = '5s'")
            .execute(&mut *transaction)
            .await
            .map_err(|source| unavailable("set retention statement timeout", source))?;
        sqlx::query("set local lock_timeout = '500ms'")
            .execute(&mut *transaction)
            .await
            .map_err(|source| unavailable("set retention lock timeout", source))?;
        // 无过期行时避免触发语句级统计更新，也不向数据库传递越界日期
        let mut delete = sqlx::query(sql);
        let expired = if let Some((oldest_sql, cutoff)) = history {
            let oldest: Option<DateTime<Utc>> = sqlx::query_scalar(oldest_sql)
                .fetch_optional(&mut *transaction)
                .await
                .map_err(|source| unavailable("read oldest retained record", source))?;
            delete = delete.bind(cutoff);
            oldest.is_some_and(|oldest| oldest < cutoff)
        } else {
            true
        };
        let deleted = if expired {
            delete
                .bind(i64::from(limit.get()))
                .execute(&mut *transaction)
                .await
                .map(|result| result.rows_affected())
                .map_err(|source| unavailable("delete expired records", source))?
        } else {
            0
        };
        transaction
            .commit()
            .await
            .map_err(|source| unavailable("commit retention batch", source))?;
        Ok(deleted)
    }
}

fn unavailable(
    operation: &'static str,
    source: impl std::error::Error + Send + Sync + 'static,
) -> AdminStoreError {
    admin_store_error("retention", postgres_unavailable(operation, source))
}

fn invalid_policy() -> AdminStoreError {
    AdminStoreError::new(
        AdminStoreErrorKind::Invalid,
        "retention settings",
        "invalid retention policy",
    )
}
