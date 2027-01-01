//! 修复只作用于尚未应用的目标迁移，修复、结构复核和原迁移记录共用事务

use sqlx::{
    Connection, Executor, PgConnection,
    migrate::{Migrate, Migration, Migrator},
};

use super::{
    catalog::{self, Repair},
    invalid,
};
use crate::{POSTGRES_LOCK_TIMEOUT, StoreResult, postgres_unavailable};

#[cfg(cpr_migration_repairs)]
static REPAIRS: Migrator = sqlx::migrate!("../../migrations/repairs");
#[cfg(not(cpr_migration_repairs))]
static REPAIRS: Migrator = Migrator::DEFAULT;

impl Repair {
    fn parse(entry: &Migration) -> StoreResult<Self> {
        let header = entry.sql.as_str().lines().next().unwrap_or_default();
        let fields: Vec<_> = header.split(' ').collect();
        if let ["--", "cpr:repair", object, observed, expected] = fields.as_slice() {
            let rule = Self {
                object: (*object).into(),
                observed: (*observed).into(),
                expected: (*expected).into(),
            };
            if rule.valid() {
                return Ok(rule);
            }
        }
        Err(invalid(format!(
            "invalid repair declaration for migration {}",
            entry.version
        )))
    }
}

pub(super) fn registered(version: i64) -> Option<&'static Migration> {
    REPAIRS.iter().find(|m| m.version == version)
}

pub(super) async fn apply(
    conn: &mut PgConnection,
    migration: &Migration,
    script: &Migration,
) -> StoreResult<()> {
    if migration.no_tx || script.no_tx {
        return Err(invalid("migration repairs require a transaction"));
    }
    let rule = Repair::parse(script)?;
    let mut tx = conn
        .begin()
        .await
        .map_err(|e| postgres_unavailable("begin migration repair", e))?;
    sqlx::query("select set_config('lock_timeout', $1, true)")
        .bind(format!("{}ms", POSTGRES_LOCK_TIMEOUT.as_millis()))
        .execute(&mut *tx)
        .await
        .map_err(|e| postgres_unavailable("bound repair lock", e))?;
    // 仅使用编译进程序并通过标识符校验的对象名，不使用发行包或数据库提供的 SQL
    sqlx::query(sqlx::AssertSqlSafe(format!(
        r#"LOCK TABLE "{}" IN ACCESS EXCLUSIVE MODE"#,
        rule.object
    )))
    .execute(&mut *tx)
    .await
    .map_err(|e| postgres_unavailable("lock migration repair object", e))?;
    let current = catalog::inspect(&mut tx, &[&rule.object]).await?;
    if current.get(&rule.object) == Some(&rule.observed) {
        tx.execute(script.sql.clone())
            .await
            .map_err(|e| postgres_unavailable("repair migration input", e))?;
        let after = catalog::inspect(&mut tx, &[&rule.object]).await?;
        if after.get(&rule.object) != Some(&rule.expected) {
            return Err(invalid(format!("repair failed to restore {}", rule.object)));
        }
        tracing::info!(target: "gateway_startup", version=migration.version, "迁移前置结构修复已通过复核，等待迁移提交");
    } else if current.get(&rule.object) != Some(&rule.expected) {
        return Err(invalid(format!(
            "unknown migration input for {}",
            rule.object
        )));
    }
    tx.apply("_sqlx_migrations", migration)
        .await
        .map_err(|e| postgres_unavailable("apply repaired migration", e))?;
    tx.commit()
        .await
        .map_err(|e| postgres_unavailable("commit repaired migration", e))
}
