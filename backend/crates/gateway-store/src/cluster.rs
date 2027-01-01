//! 校验部署身份与时区，避免副本使用不同的协调库或在 Redis 丢失状态后重新发放容量

use gateway_core::time::DeploymentTimeZone;
use redis::aio::ConnectionManager;
use serde::Deserialize;
use sqlx::{PgPool, postgres::PgExecutor};

use crate::{
    StoreConfig, StoreError, StoreResult, postgres, postgres_unavailable, redis_unavailable,
};

const PREFIX: &str = "codex-proxy-rs";

fn cluster_prefix(id: &str) -> String {
    format!("{PREFIX}-{id}")
}

fn invalid(message: &'static str) -> StoreError {
    StoreError::InvalidData {
        entity: "cluster identity",
        message: message.to_owned(),
        source: None,
    }
}

/// 缺省时沿用单机命名空间，显式传入空值必须拒绝启动
pub fn cluster_id() -> StoreResult<Option<String>> {
    let Some(id) = crate::optional_environment_value("CPR_CLUSTER_ID")? else {
        return Ok(None);
    };
    if !(1..=63).contains(&id.len())
        || id.starts_with('-')
        || id.ends_with('-')
        || !id
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
    {
        return Err(invalid(
            "CPR_CLUSTER_ID must be a lowercase DNS label of 1 to 63 bytes",
        ));
    }
    Ok(Some(id))
}

/// 标记一致仅表示部署代次相同，无法证明租约和会话完整
#[derive(Debug, PartialEq, Eq)]
pub enum CoordinationStatus {
    Matching,
    Missing,
    Mismatch,
}

/// 区分确定未写入和发出写请求后无法确认结果，避免把失答当作失败重试
#[derive(Debug, thiserror::Error)]
pub enum RedisRecoveryError {
    #[error(transparent)]
    Rejected(StoreError),
    #[error("Redis recovery could not be confirmed ({0})")]
    Unconfirmed(#[source] StoreError),
}

pub(crate) struct CoordinationMarker {
    key: String,
    pub(crate) generation: String,
}

impl CoordinationMarker {
    async fn load(
        connection: impl PgExecutor<'_>,
        id: &str,
        timezone: DeploymentTimeZone,
    ) -> StoreResult<(Self, bool)> {
        let (bound, zone, generation, initialized): (String, String, String, bool) =
            sqlx::query_as(
                "select cluster_id, cluster_timezone, coordination_generation::text, coordination_initialized
                 from runtime_settings where id = 1 and cluster_id is not null",
            )
            .fetch_optional(connection)
            .await
            .map_err(|err| postgres_unavailable("read cluster identity", err))?
            .ok_or_else(|| invalid("cluster is not initialized"))?;
        if bound != id || zone != timezone.name() {
            return Err(invalid(
                "CPR_CLUSTER_ID or host.timezone does not match this database",
            ));
        }
        let marker = Self {
            key: format!("{}:coordination:v1", cluster_prefix(id)),
            generation,
        };
        Ok((marker, initialized))
    }

    async fn status(&self, connection: &mut ConnectionManager) -> StoreResult<CoordinationStatus> {
        let current = redis::cmd("GET")
            .arg(&self.key)
            .query_async::<Option<String>>(connection)
            .await
            .map_err(|err| redis_unavailable("read cluster marker", err))?;
        Ok(match current {
            None => CoordinationStatus::Missing,
            Some(value) if value == self.generation => CoordinationStatus::Matching,
            Some(_) => CoordinationStatus::Mismatch,
        })
    }

    pub(crate) async fn verify(&self, connection: &mut ConnectionManager) -> StoreResult<()> {
        if self.status(connection).await? != CoordinationStatus::Matching {
            return Err(invalid(
                "Redis coordination state is missing or belongs to another database",
            ));
        }
        Ok(())
    }
}

/// 单独加载集群运维配置，沿用 store 配置格式，不向常驻实例暴露恢复入口
#[derive(Deserialize)]
#[serde(transparent)]
pub struct ClusterConfig(StoreConfig);

impl ClusterConfig {
    #[must_use]
    pub fn with_timezone(self, timezone: DeploymentTimeZone) -> Self {
        Self(self.0.with_timezone(timezone))
    }

    // 运维命令不组装 StoreBundle，避免首次注册、迁移和启动期清理
    async fn existing_cluster(self) -> StoreResult<(CoordinationMarker, ConnectionManager)> {
        let id = cluster_id()?.ok_or_else(|| invalid("CPR_CLUSTER_ID is required"))?;
        let mut config = self.0;
        config.resolve_connections()?;
        let pool = postgres::connect_verified(&config.database_url()?, config.pool, true).await?;
        let (marker, initialized) = CoordinationMarker::load(&pool, &id, config.timezone).await?;
        if !initialized {
            return Err(invalid("cluster coordination is not initialized"));
        }
        let (_, connection) = config.connect_redis().await?;
        Ok((marker, connection))
    }

    pub async fn check(self) -> StoreResult<CoordinationStatus> {
        let (marker, mut connection) = self.existing_cluster().await?;
        marker.status(&mut connection).await
    }

    /// 仅限旧写入方已隔离、租约风险已解除的独立协调库
    pub async fn recover_empty_redis(self) -> Result<(), RedisRecoveryError> {
        // 检查整个逻辑库与写入必须原子执行，不能把局部丢键当作空库
        const RESTORE_EMPTY: &str = r"
if redis.call('DBSIZE') ~= 0 then return 0 end
if redis.call('SET', KEYS[1], ARGV[1], 'NX') then return 1 end
return 0
";
        let (marker, mut connection) = self
            .existing_cluster()
            .await
            .map_err(RedisRecoveryError::Rejected)?;
        let restored = redis::cmd("EVAL")
            .arg(RESTORE_EMPTY)
            .arg(1)
            .arg(&marker.key)
            .arg(&marker.generation)
            .query_async::<i64>(&mut connection)
            .await
            .map_err(|err| {
                RedisRecoveryError::Unconfirmed(redis_unavailable("restore cluster marker", err))
            })?;
        if restored != 1 {
            return Err(RedisRecoveryError::Rejected(invalid(
                "Redis database is not empty, recovery refused",
            )));
        }
        marker
            .verify(&mut connection)
            .await
            .map_err(RedisRecoveryError::Unconfirmed)
    }
}

pub(crate) async fn namespace(
    id: Option<&str>,
    pool: &PgPool,
    redis: &ConnectionManager,
    timezone: DeploymentTimeZone,
    read_only: bool,
) -> StoreResult<(String, Option<CoordinationMarker>)> {
    let Some(id) = id else {
        if !read_only
            && sqlx::query_scalar::<_, bool>(
                "select cluster_id is not null from runtime_settings where id = 1",
            )
            .fetch_one(pool)
            .await
            .map_err(|err| postgres_unavailable("check cluster binding", err))?
        {
            return Err(invalid(
                "database is bound to a cluster, set CPR_CLUSTER_ID",
            ));
        }
        return Ok((PREFIX.to_owned(), None));
    };
    if !read_only {
        // 先固定代次，Redis 写入成功但数据库确认失败时可重试同一个值
        sqlx::query(
            "update runtime_settings set cluster_id = $1, cluster_timezone = $2,
                         coordination_generation = gen_random_uuid()
                     where id = 1 and cluster_id is null",
        )
        .bind(id)
        .bind(timezone.name())
        .execute(pool)
        .await
        .map_err(|err| postgres_unavailable("register cluster", err))?;
    }
    let mut tx = pool
        .begin()
        .await
        .map_err(|err| postgres_unavailable("begin cluster check", err))?;
    let (marker, initialized) = CoordinationMarker::load(&mut *tx, id, timezone).await?;
    let mut connection = redis.clone();
    // 只有第一次初始化协调标记需要串行化，已绑定的副本不占用配置行锁
    if !initialized && !read_only {
        let initializing = sqlx::query(
            "select 1 from runtime_settings where id = 1 and not coordination_initialized
                and coordination_generation::text = $1 for update",
        )
        .bind(&marker.generation)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|err| postgres_unavailable("lock cluster identity", err))?;
        if initializing.is_some() {
            redis::cmd("SET")
                .arg(&marker.key)
                .arg(&marker.generation)
                .arg("NX")
                .query_async::<Option<String>>(&mut connection)
                .await
                .map_err(|err| redis_unavailable("initialize cluster marker", err))?;
            sqlx::query("update runtime_settings set coordination_initialized = true where id = 1")
                .execute(&mut *tx)
                .await
                .map_err(|err| postgres_unavailable("confirm cluster marker", err))?;
        }
    }
    marker.verify(&mut connection).await?;
    tx.commit()
        .await
        .map_err(|err| postgres_unavailable("finish cluster check", err))?;
    Ok((cluster_prefix(id), Some(marker)))
}
