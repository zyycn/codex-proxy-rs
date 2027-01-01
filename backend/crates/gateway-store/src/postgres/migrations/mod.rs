//! 统一管理迁移锁、历史核验和全量执行，只读预检与滚动升级各自判断允许的目标

mod catalog;
mod preflight;
mod repair;
mod rolling;

pub(crate) use preflight::PgMigrationStore;
pub(crate) use rolling::check;
pub(super) use rolling::verify;

use sqlx::{
    PgConnection, PgPool,
    migrate::{Migrate, Migration, Migrator},
    postgres::PgExecutor,
};

use crate::{MigrationMode, StoreError, StoreResult, postgres_unavailable};

#[derive(sqlx::FromRow)]
struct Applied {
    version: i64,
    description: String,
    success: bool,
    checksum: Vec<u8>,
}

fn invalid(message: impl Into<String>) -> StoreError {
    StoreError::InvalidData {
        source: None,
        entity: "PostgreSQL migrations",
        message: message.into(),
    }
}

fn forward_migrations() -> Vec<&'static Migration> {
    MIGRATOR
        .iter()
        .filter(|m| !m.migration_type.is_down_migration())
        .collect()
}

static MIGRATOR: Migrator = sqlx::migrate!("../../migrations");

async fn history(executor: impl PgExecutor<'_>) -> StoreResult<Vec<Applied>> {
    sqlx::query_as(
        "SELECT version, description, success, checksum FROM _sqlx_migrations ORDER BY version",
    )
    .fetch_all(executor)
    .await
    .map_err(|source| {
        postgres_unavailable("verify PostgreSQL migrations; run migrate first", source)
    })
}

/// 对比已写入的历史前缀。集群启动可能接受额外的滚动批次，完整迁移与在线更新不接受
fn history_conflict<'a>(
    applied: &[Applied],
    mut expected: impl Iterator<Item = (i64, &'a [u8])>,
) -> Option<i64> {
    for row in applied {
        if let Some((version, checksum)) = expected.next()
            && (row.version != version || row.checksum != checksum)
        {
            return Some(version.min(row.version));
        }
        if !row.success {
            return Some(row.version);
        }
    }
    None
}

async fn checked_history(
    executor: impl PgExecutor<'_>,
    expected: &[&Migration],
) -> StoreResult<Vec<Applied>> {
    let applied = history(executor).await?;
    let checksums = expected.iter().map(|m| (m.version, m.checksum.as_ref()));
    if let Some(version) = history_conflict(&applied, checksums) {
        return Err(invalid(format!(
            "migration {version} is incomplete or incompatible with this build"
        )));
    }
    Ok(applied)
}

pub(super) async fn apply(pool: &PgPool, mode: MigrationMode) -> StoreResult<()> {
    let mut conn = pool
        .acquire()
        .await
        .map_err(|e| postgres_unavailable("connect for migrations", e))?;
    // 会话锁随专用连接关闭而释放，包括中断和失败路径
    conn.close_on_drop();
    match mode {
        MigrationMode::Full => full(&mut conn).await,
        MigrationMode::Rolling => rolling::apply(&mut conn).await,
    }
}

async fn full(conn: &mut PgConnection) -> StoreResult<()> {
    conn.lock()
        .await
        .map_err(|e| postgres_unavailable("lock PostgreSQL for migrations", e))?;
    conn.ensure_migrations_table("_sqlx_migrations")
        .await
        .map_err(|e| postgres_unavailable("initialize migration history", e))?;
    let expected = forward_migrations();
    let applied = checked_history(&mut *conn, &expected).await?;
    let pending = expected
        .get(applied.len()..)
        .ok_or_else(|| invalid("database is newer than this migrator"))?;
    for migration in pending {
        if let Some(script) = repair::registered(migration.version) {
            repair::apply(conn, migration, script).await?;
        } else {
            conn.apply("_sqlx_migrations", migration)
                .await
                .map_err(|e| postgres_unavailable("apply PostgreSQL migration", e))?;
        }
    }
    Ok(())
}
