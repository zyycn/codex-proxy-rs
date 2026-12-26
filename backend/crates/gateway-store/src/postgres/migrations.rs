//! 迁移执行与多节点启动校验，滚动升级只允许一个显式声明的兼容批次

use sha2::{Digest, Sha256};
use sqlx::{
    Connection, PgPool,
    migrate::{Migrate, Migration, Migrator},
    postgres::PgExecutor,
};

use crate::{
    MigrationCheck, MigrationMode, POSTGRES_LOCK_TIMEOUT, POSTGRES_STATEMENT_TIMEOUT, StoreError,
    StoreResult, postgres_unavailable,
};

static MIGRATOR: Migrator = sqlx::migrate!("../../migrations");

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

/// 逐条核对共有的历史，启动和迁移分别判断缺失与多余记录
async fn checked_history(
    executor: impl PgExecutor<'_>,
    expected: &[&Migration],
) -> StoreResult<Vec<Applied>> {
    let applied: Vec<Applied> = sqlx::query_as(
        "SELECT version, description, success, checksum FROM _sqlx_migrations ORDER BY version",
    )
    .fetch_all(executor)
    .await
    .map_err(|source| {
        postgres_unavailable("verify PostgreSQL migrations; run migrate first", source)
    })?;
    for (i, row) in applied.iter().enumerate() {
        if !row.success
            || expected
                .get(i)
                .is_some_and(|m| row.version != m.version || row.checksum != m.checksum.as_ref())
        {
            return Err(invalid(format!(
                "migration {} is incomplete or incompatible with this build",
                row.version
            )));
        }
    }
    Ok(applied)
}

// SQLx 的描述随新记录一起提交，旧程序可据此核对整批编号和校验和，不修改历史记录
fn batch_marker<'a>(base: i64, entries: impl Iterator<Item = (i64, &'a [u8])>) -> String {
    let mut hash = Sha256::new();
    hash.update(base.to_be_bytes());
    for (version, checksum) in entries {
        hash.update(version.to_be_bytes());
        hash.update(checksum);
    }
    format!(
        " [cpr:rolling-from={base} batch={}]",
        hex::encode(hash.finalize())
    )
}

pub(super) async fn verify(pool: &PgPool) -> StoreResult<()> {
    let expected = forward_migrations();
    let applied = checked_history(pool, &expected).await?;
    verify_startup(&expected, &applied)
}

fn verify_startup(expected: &[&Migration], applied: &[Applied]) -> StoreResult<()> {
    if let Some(missing) = expected.get(applied.len()) {
        return Err(invalid(format!(
            "migration {} is missing, run migrate first",
            missing.version
        )));
    }
    let extra = &applied[expected.len()..];
    if extra.is_empty() {
        return Ok(());
    }
    let base = expected
        .last()
        .ok_or_else(|| invalid("missing migration baseline"))?
        .version;
    let marker = batch_marker(
        base,
        extra.iter().map(|m| (m.version, m.checksum.as_slice())),
    );
    if extra.iter().any(|m| !m.description.ends_with(&marker)) {
        return Err(invalid(format!(
            "database is outside the rolling upgrade window for migration {base}"
        )));
    }
    Ok(())
}

async fn require_cluster(conn: &mut sqlx::PgConnection) -> StoreResult<()> {
    let bound: bool =
        sqlx::query_scalar("SELECT coordination_initialized FROM runtime_settings WHERE id = 1")
            .fetch_one(conn)
            .await
            .map_err(|e| postgres_unavailable("check rolling migration deployment", e))?;
    if !bound {
        return Err(invalid("rolling migration requires an initialized cluster"));
    }
    Ok(())
}

/// 预检与执行共用校验规则，只读快照不持有迁移锁，执行时仍须重新核验
pub(crate) async fn check(pool: &PgPool) -> StoreResult<MigrationCheck> {
    let mut tx = pool
        .begin()
        .await
        .map_err(|e| postgres_unavailable("begin migration check", e))?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await
        .map_err(|e| postgres_unavailable("isolate migration check", e))?;
    let expected = forward_migrations();
    let applied = checked_history(&mut *tx, &expected).await?;
    let database = applied
        .last()
        .ok_or_else(|| invalid("rolling migration requires an existing cluster"))?
        .version;
    let target = expected
        .last()
        .ok_or_else(|| invalid("missing migration baseline"))?
        .version;
    let status = if database < target {
        rolling_batch(&expected, &applied)?;
        MigrationCheck::Rolling { database, target }
    } else {
        verify_startup(&expected, &applied)?;
        if database == target {
            MigrationCheck::Current { version: target }
        } else {
            MigrationCheck::Rollback { database, target }
        }
    };
    require_cluster(&mut tx).await?;
    tx.commit()
        .await
        .map_err(|e| postgres_unavailable("finish migration check", e))?;
    Ok(status)
}

pub(super) async fn apply(pool: &PgPool, mode: MigrationMode) -> StoreResult<()> {
    if mode == MigrationMode::Full {
        return MIGRATOR
            .run(pool)
            .await
            .map_err(|e| postgres_unavailable("apply PostgreSQL migrations", e));
    }

    // 与全量迁移共用 SQLx 会话锁，校验、DDL 和整批记录在同一事务完成
    let mut conn = pool
        .acquire()
        .await
        .map_err(|e| postgres_unavailable("connect for rolling migration", e))?;
    conn.close_on_drop();
    let mut tx = conn
        .begin()
        .await
        .map_err(|e| postgres_unavailable("begin rolling migration", e))?;
    sqlx::query(
        "select set_config('lock_timeout', $1, true), set_config('statement_timeout', $2, true)",
    )
    .bind(format!("{}ms", POSTGRES_LOCK_TIMEOUT.as_millis()))
    .bind(format!("{}ms", POSTGRES_STATEMENT_TIMEOUT.as_millis()))
    .execute(&mut *tx)
    .await
    .map_err(|e| postgres_unavailable("configure rolling migration timeouts", e))?;
    tx.lock()
        .await
        .map_err(|e| postgres_unavailable("lock PostgreSQL for rolling migration", e))?;
    let expected = forward_migrations();
    let applied = checked_history(&mut *tx, &expected).await?;
    let batch = rolling_batch(&expected, &applied)?;
    require_cluster(&mut tx).await?;
    for entry in batch {
        tx.apply("_sqlx_migrations", &entry)
            .await
            .map_err(|e| postgres_unavailable("apply rolling PostgreSQL migration", e))?;
    }
    tx.commit()
        .await
        .map_err(|e| postgres_unavailable("commit rolling PostgreSQL migrations", e))
}

/// 兼容声明随 SQL 一起冻结，同一批次的所有变更必须允许同一个旧版本继续读写
fn rolling_batch(expected: &[&Migration], applied: &[Applied]) -> StoreResult<Vec<Migration>> {
    let pending = expected
        .get(applied.len()..)
        .ok_or_else(|| invalid("database is newer than this migrator"))?;
    let base = applied
        .last()
        .ok_or_else(|| invalid("rolling migration requires an existing cluster"))?
        .version;
    let declaration = format!("-- cpr:rolling-from={base}");
    for m in pending {
        if m.no_tx || m.sql.as_str().lines().next() != Some(declaration.as_str()) {
            return Err(invalid(format!(
                "migration {} does not support a rolling upgrade from {base}",
                m.version
            )));
        }
    }
    let marker = batch_marker(
        base,
        pending.iter().map(|m| (m.version, m.checksum.as_ref())),
    );
    let mut batch = Vec::with_capacity(pending.len());
    for &migration in pending {
        let mut entry = migration.clone();
        entry.description.to_mut().push_str(&marker);
        batch.push(entry);
    }
    Ok(batch)
}
