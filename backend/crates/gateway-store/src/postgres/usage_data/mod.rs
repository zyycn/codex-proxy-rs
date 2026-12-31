//! 复用请求明细和聚合存储的有界维护入口，不管理插件工作流

mod aggregates;
mod read;
mod records;
mod scan;

use super::{ObservabilityConnection, ObservabilityQueryBudget};
use crate::{StoreError, StoreResult, postgres_unavailable};
use chrono::{DateTime, Utc};
use gateway_admin::{model::usage_data::*, ports::usage_data::*};
use sqlx::{Connection as _, PgPool, Postgres, Row, Transaction};
use std::collections::BTreeSet;

#[derive(Clone)]
pub struct PgUsageDataStore {
    pool: PgPool,
    budget: ObservabilityQueryBudget,
}
impl PgUsageDataStore {
    #[must_use]
    pub const fn new(pool: PgPool, budget: ObservabilityQueryBudget) -> Self {
        Self { pool, budget }
    }
}

#[async_trait::async_trait]
impl UsageDataStore for PgUsageDataStore {
    async fn open_read(
        &self,
        query: UsageReadQuery,
        cancellation: gateway_core::lifecycle::CancellationToken,
    ) -> UsageDataResult<Box<dyn UsageReadSession>> {
        Ok(read::open(self, query, cancellation))
    }
    async fn get_record(&self, request: GetUsageRecord) -> UsageDataResult<UsageRecord> {
        self.budget
            .run(&self.pool, "usage record", |mut connection| async move {
                let mut tx = begin(&mut connection).await?;
                records::get(&mut tx, request).await
            })
            .await
            .map_err(public_error)
    }
    async fn list_records(&self, request: UsagePageQuery) -> UsageDataResult<UsageRecordPage> {
        self.budget
            .run(&self.pool, "usage records", |mut connection| async move {
                let mut tx = begin(&mut connection).await?;
                records::list(&mut tx, request).await
            })
            .await
            .map_err(public_error)
    }
    async fn write_records(&self, command: StoredUsageWrite) -> UsageDataResult<UsageWriteResult> {
        self.budget
            .run(
                &self.pool,
                "write usage records",
                |mut connection| async move {
                    let mut tx = begin(&mut connection).await?;
                    let (changes, events) = split_events(command.changes);
                    let changed_ids = records::write(&mut tx, &changes).await?;
                    audit(&mut tx, &events).await?;
                    tx.commit().await.map_err(db_error)?;
                    Ok(UsageWriteResult { changed_ids })
                },
            )
            .await
            .map_err(public_error)
    }
    async fn list_aggregates(
        &self,
        request: UsagePageQuery,
    ) -> UsageDataResult<UsageAggregatePage> {
        self.budget
            .run(
                &self.pool,
                "usage aggregates",
                |mut connection| async move {
                    let mut tx = begin(&mut connection).await?;
                    aggregates::list(&mut tx, request).await
                },
            )
            .await
            .map_err(public_error)
    }
    async fn write_aggregates(
        &self,
        command: StoredAggregateWrite,
    ) -> UsageDataResult<UsageAggregateWriteResult> {
        self.budget
            .run(&self.pool, "write usage aggregates", |mut connection| async move {
                let mut tx = begin(&mut connection).await?;
                let (changes, events) = split_events(command.changes);
                let changed = aggregates::write(&mut tx, changes).await?;
                audit(&mut tx, &events).await?;
                // 沿用现有统计发布代次，让读缓存能观察到直接维护的聚合值
                sqlx::query("update request_analytics_build_state set generation=generation+1,updated_at=clock_timestamp() where singleton")
                    .execute(&mut *tx).await.map_err(db_error)?;
                tx.commit().await.map_err(db_error)?;
                Ok(UsageAggregateWriteResult { changed })
            })
            .await
            .map_err(public_error)
    }
}

fn split_events<T>(
    changes: Vec<(T, gateway_admin::model::auth::AdminAuditEvent)>,
) -> (Vec<T>, Vec<super::AdminAuditEvent>) {
    changes
        .into_iter()
        .map(|(change, event)| (change, super::unversioned_audit_event(event)))
        .unzip()
}

// 只合并连续同类且目标互异的操作，重复键必须能看到上一次写入
// 审计仍按原始顺序收集，所有分段共享同一事务和执行预算
fn write_batches<'a, T, K: Ord>(
    mut changes: &'a [T],
    key: impl Fn(&'a T) -> K,
) -> impl Iterator<Item = &'a [T]> {
    std::iter::from_fn(move || {
        let kind = std::mem::discriminant(changes.first()?);
        let mut keys = BTreeSet::new();
        let len = changes
            .iter()
            .take(USAGE_DATA_MAX_TARGETS)
            .take_while(|change| {
                std::mem::discriminant(*change) == kind && keys.insert(key(change))
            })
            .count();
        let (batch, remaining) = changes.split_at(len);
        changes = remaining;
        Some(batch)
    })
}

async fn begin(connection: &mut ObservabilityConnection) -> StoreResult<Transaction<'_, Postgres>> {
    let timeout = connection.query_timeout();
    let mut tx = connection.begin().await.map_err(db_error)?;
    sqlx::query(
        "select set_config('statement_timeout',$1,true),set_config('lock_timeout',$1,true)",
    )
    .bind(format!("{}ms", timeout.as_millis()))
    .execute(&mut *tx)
    .await
    .map_err(db_error)?;
    Ok(tx)
}
fn at(ms: i64) -> StoreResult<DateTime<Utc>> {
    DateTime::from_timestamp_millis(ms).ok_or_else(|| invalid("invalid usage time"))
}
pub(super) fn invalid(message: &str) -> StoreError {
    StoreError::InvalidData {
        entity: "usage data",
        message: message.into(),
        source: None,
    }
}
fn db_error(error: sqlx::Error) -> StoreError {
    if error
        .as_database_error()
        .and_then(|e| e.code())
        .is_some_and(|code| code.starts_with("22") || code.starts_with("23"))
    {
        return invalid("usage value violates storage constraints").with_source(error);
    }
    postgres_unavailable("usage storage operation", error)
}
fn public_error(error: StoreError) -> UsageDataError {
    let kind = match error {
        StoreError::InvalidData { .. } => UsageErrorKind::InvalidInput,
        StoreError::NotFound { .. } => UsageErrorKind::NotFound,
        StoreError::Conflict { .. } => UsageErrorKind::Conflict,
        StoreError::Unavailable { .. } => UsageErrorKind::Unavailable,
    };
    tracing::debug!(%error,"usage operation failed");
    UsageDataError::new(
        kind,
        match kind {
            UsageErrorKind::InvalidInput => "数据不符合存储格式或数值范围",
            UsageErrorKind::NotFound => "记录不存在",
            UsageErrorKind::Conflict => "请求仍在运行，无法维护",
            _ => "存储操作失败或超出资源预算",
        },
    )
}
async fn audit(
    tx: &mut Transaction<'_, Postgres>,
    events: &[super::AdminAuditEvent],
) -> StoreResult<()> {
    for batch in events.chunks(USAGE_DATA_MAX_TARGETS) {
        super::insert_admin_audit_events(&mut **tx, batch).await?;
    }
    Ok(())
}
