//! PostgreSQL 迁移屏障、连接池与会话级资源预算

use std::{
    sync::{Arc, OnceLock},
    time::Duration,
};

use sqlx::{
    Connection, PgConnection, PgPool, Postgres,
    pool::PoolConnection,
    postgres::{PgConnectOptions, PgPoolOptions},
};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::{
    POSTGRES_IDLE_TRANSACTION_TIMEOUT, POSTGRES_LOCK_TIMEOUT, POSTGRES_STATEMENT_TIMEOUT,
    StoreError, StorePoolConfig, StoreResult, postgres_unavailable,
};

static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("../../migrations");

/// 建立 PostgreSQL pool 并只执行冻结的 migration 集
pub async fn connect_and_migrate(
    database_url: &str,
    pool_config: StorePoolConfig,
) -> StoreResult<PgPool> {
    pool_config.validate()?;
    let connect_options = migrate(database_url).await?;
    connect_pool(connect_options, pool_config, false).await
}

pub(crate) async fn migrate(database_url: &str) -> StoreResult<PgConnectOptions> {
    if database_url.trim().is_empty() {
        return Err(StoreError::InvalidData {
            source: None,
            entity: "PostgreSQL configuration",
            message: "database URL is empty".to_owned(),
        });
    }
    let connect_options = database_url
        .parse::<PgConnectOptions>()
        .map_err(|source| postgres_unavailable("parse PostgreSQL connection options", source))?;
    let migration_pool = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(
            connect_options
                .clone()
                .application_name("codex-proxy-rs:migration"),
        )
        .await
        .map_err(|source| postgres_unavailable("connect PostgreSQL for migrations", source))?;
    let started = tokio::time::Instant::now();
    tracing::info!(target: "gateway_startup", "开始检查并执行数据库迁移");
    let result = {
        let migration = MIGRATOR.run(&migration_pool);
        tokio::pin!(migration);
        let progress_interval = Duration::from_secs(15);
        let mut progress = tokio::time::interval_at(started + progress_interval, progress_interval);
        progress.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                result = &mut migration => break result,
                _ = progress.tick() => {
                    // 迁移或迁移锁等待都不能被进度提示中断，不将已等待时间冒充完成比例
                    tracing::info!(target: "gateway_startup", elapsed_seconds = started.elapsed().as_secs(),
                        "数据库迁移仍在执行或等待锁，请等待完成，避免重复重启");
                }
            }
        }
    };
    migration_pool.close().await;
    if let Err(error) = result {
        tracing::error!(target: "gateway_startup", elapsed_seconds = started.elapsed().as_secs_f64(),
            "数据库迁移失败");
        return Err(postgres_unavailable("apply PostgreSQL migrations", error));
    }
    tracing::info!(target: "gateway_startup", elapsed_seconds = started.elapsed().as_secs_f64(),
        "数据库迁移检查完成");

    Ok(connect_options)
}

/// 集群实例只接受本构建声明的完整结构，校验过程不能建表、迁移或修改 SQLx 记录
pub(crate) async fn connect_verified(
    database_url: &str,
    pool_config: StorePoolConfig,
) -> StoreResult<PgPool> {
    let options = database_url
        .parse::<PgConnectOptions>()
        .map_err(|source| postgres_unavailable("parse PostgreSQL connection options", source))?;
    let pool = connect_pool(options, pool_config, false).await?;
    let applied: Vec<(i64, bool, Vec<u8>)> =
        sqlx::query_as("SELECT version, success, checksum FROM _sqlx_migrations ORDER BY version")
            .fetch_all(&pool)
            .await
            .map_err(|source| {
                postgres_unavailable("verify PostgreSQL migrations; run migrate first", source)
            })?;
    let mut expected = MIGRATOR
        .iter()
        .filter(|entry| !entry.migration_type.is_down_migration());
    for (version, success, checksum) in applied {
        if !success
            || !expected.next().is_some_and(|entry| {
                entry.version == version && entry.checksum.as_ref() == checksum
            })
        {
            return Err(StoreError::InvalidData {
                source: None,
                entity: "PostgreSQL migrations",
                message: format!(
                    "migration {version} is incomplete or incompatible with this build"
                ),
            });
        }
    }
    if let Some(missing) = expected.next() {
        return Err(StoreError::InvalidData {
            source: None,
            entity: "PostgreSQL migrations",
            message: format!(
                "migration {} is missing, run migrate first",
                missing.version
            ),
        });
    }
    Ok(pool)
}

/// 帮助查询不执行迁移，并用连接默认只读事务阻止意外业务写入
pub(crate) async fn connect_read_only(
    database_url: &str,
    pool_config: StorePoolConfig,
) -> StoreResult<PgPool> {
    pool_config.validate()?;
    let options = database_url
        .parse::<PgConnectOptions>()
        .map_err(|source| postgres_unavailable("parse PostgreSQL connection options", source))?;
    connect_pool(options, pool_config, true).await
}

async fn connect_pool(
    connect_options: PgConnectOptions,
    pool_config: StorePoolConfig,
    read_only: bool,
) -> StoreResult<PgPool> {
    let statement_timeout = postgres_duration_setting(POSTGRES_STATEMENT_TIMEOUT);
    let lock_timeout = postgres_duration_setting(POSTGRES_LOCK_TIMEOUT);
    let idle_in_transaction_session_timeout =
        postgres_duration_setting(POSTGRES_IDLE_TRANSACTION_TIMEOUT);
    let pool = PgPoolOptions::new()
        .max_connections(pool_config.max_connections)
        .acquire_timeout(pool_config.acquire_timeout())
        // SQLx 归还连接时已 ping 并清理未结束事务，热连接再次借出时避免重复往返
        // 超过一个取连接预算都未使用的连接仍先探活，失效时由池丢弃并重取
        .test_before_acquire(false)
        .before_acquire(move |connection, metadata| {
            Box::pin(async move {
                if metadata.idle_for >= pool_config.acquire_timeout() {
                    connection.ping().await?;
                }
                Ok(true)
            })
        })
        .after_connect(move |connection, _metadata| {
            let statement_timeout = statement_timeout.clone();
            let lock_timeout = lock_timeout.clone();
            let idle_in_transaction_session_timeout = idle_in_transaction_session_timeout.clone();
            Box::pin(async move {
                sqlx::query(
                    "select set_config('statement_timeout', $1, false),
                            set_config('lock_timeout', $2, false),
                            set_config('idle_in_transaction_session_timeout', $3, false),
                            set_config('default_transaction_read_only', $4, false),
                            set_config('TimeZone', 'UTC', false)",
                )
                .bind(statement_timeout)
                .bind(lock_timeout)
                .bind(idle_in_transaction_session_timeout)
                .bind(if read_only { "on" } else { "off" })
                .execute(connection)
                .await?;
                Ok(())
            })
        })
        .connect_with(connect_options.application_name("codex-proxy-rs"))
        .await
        .map_err(|source| postgres_unavailable("connect PostgreSQL", source))?;
    Ok(pool)
}

fn postgres_duration_setting(duration: std::time::Duration) -> String {
    format!("{}ms", duration.as_millis())
}

/// 插件调用和重置卡共用独立的有界会话池，持锁期间仍可使用业务池执行回调
pub(crate) struct AdvisorySessions {
    source: PgPool,
    sessions: OnceLock<PgPool>,
    slots: Arc<Semaphore>,
}

impl AdvisorySessions {
    pub(crate) fn new(pool: &PgPool) -> Self {
        Self {
            source: pool.clone(),
            sessions: OnceLock::new(),
            slots: Arc::new(Semaphore::new(pool.options().get_max_connections() as usize)),
        }
    }

    pub(super) async fn try_acquire(&self) -> Result<Option<AdvisorySession>, sqlx::Error> {
        // 到达活跃调用上限时立即拒绝，不能让等待名额的回调拖住父调用
        let Ok(slot) = self.slots.clone().try_acquire_owned() else {
            return Ok(None);
        };
        if self.source.is_closed() {
            return Err(sqlx::Error::PoolClosed);
        }
        let sessions = self.sessions.get_or_init(|| {
            self.source
                .options()
                .clone()
                .min_connections(0)
                .after_release(|connection, _| {
                    Box::pin(async move {
                        // 只清理专用连接。取消或出错同样走归还路径，清锁失败时 SQLx 丢弃会话
                        sqlx::query("select pg_advisory_unlock_all()")
                            .execute(connection)
                            .await?;
                        Ok(true)
                    })
                })
                .connect_lazy_with((*self.source.connect_options()).clone())
        });
        Ok(Some(AdvisorySession {
            connection: sessions.acquire().await?,
            _slot: slot,
        }))
    }
}

pub(super) struct AdvisorySession {
    connection: PoolConnection<Postgres>,
    _slot: OwnedSemaphorePermit,
}

impl AdvisorySession {
    pub(super) fn connection(&mut self) -> &mut PgConnection {
        &mut self.connection
    }
}
