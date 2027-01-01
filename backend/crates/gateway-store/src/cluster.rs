//! 校验部署身份与时区，避免副本使用不同的协调库或在 Redis 丢失状态后重新发放容量

use gateway_core::time::DeploymentTimeZone;
use redis::aio::ConnectionManager;
use sqlx::PgPool;

use crate::{StoreError, StoreResult, postgres_unavailable, redis_unavailable};

impl StoreError {
    /// 仅使用操作位置、驱动类型和协议错误码，不格式化错误详情。
    #[must_use]
    pub fn redis_startup_code(&self) -> u8 {
        use redis::ErrorKind;
        let Self::Unavailable {
            message, source, ..
        } = self
        else {
            return 45;
        };
        let offset = match message.as_str() {
            "create Redis client" => return 50,
            "connect Redis manager" => 50,
            "read cluster marker" => 60,
            _ => return 45,
        };
        let Some(err) = source
            .as_ref()
            .and_then(|e| e.downcast_ref::<redis::RedisError>())
        else {
            return 45;
        };
        // 建连超时可以覆盖解析、TCP 和认证；不根据字符串猜测具体一步。
        let class = match err.code() {
            Some("NOAUTH" | "WRONGPASS") => 4,
            Some("NOPERM") => 5,
            Some("WRONGTYPE") => 6,
            _ if err.kind() == ErrorKind::AuthenticationFailed => 4,
            _ if err.is_timeout() => 2,
            _ if err.is_connection_refusal() => 3,
            _ if err.is_connection_dropped() => 7,
            _ => match err.kind() {
                ErrorKind::InvalidClientConfig => 1,
                ErrorKind::UnexpectedReturnType | ErrorKind::Parse => 6,
                ErrorKind::Server(_) | ErrorKind::Extension => 8,
                ErrorKind::Io => {
                    use std::error::Error;
                    if offset == 50
                        && err
                            .source()
                            .and_then(|e| e.downcast_ref::<std::io::Error>())
                            .is_some_and(|io| {
                                io.kind() == std::io::ErrorKind::Other
                                    && io.raw_os_error().is_none()
                            })
                    {
                        // 系统名称解析失败也可能被折叠到此类，无法单凭此码断定 DNS 故障。
                        return 60;
                    }
                    9
                }
                _ => return 45,
            },
        };
        offset + class
    }
}

const PREFIX: &str = "codex-proxy-rs";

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

pub(crate) struct CoordinationMarker {
    key: String,
    pub(crate) generation: String,
}

enum MarkerState {
    Same,
    Missing,
    Different,
}

impl CoordinationMarker {
    async fn check(&self, connection: &mut ConnectionManager) -> StoreResult<MarkerState> {
        let current = redis::cmd("GET")
            .arg(&self.key)
            .query_async::<Option<String>>(connection)
            .await
            .map_err(|err| redis_unavailable("read cluster marker", err))?;
        Ok(match current {
            None => MarkerState::Missing,
            Some(value) if value == self.generation => MarkerState::Same,
            Some(_) => MarkerState::Different,
        })
    }

    pub(crate) async fn verify(&self, connection: &mut ConnectionManager) -> StoreResult<()> {
        if !matches!(self.check(connection).await?, MarkerState::Same) {
            return Err(invalid(
                "Redis coordination state is missing or belongs to another database",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum ClusterStartup {
    #[default]
    Normal,
    Verify,
    Recover(u64),
}

impl crate::StoreConfig {
    /// 已有集群核同成功前禁止注册和初始化
    pub fn require_existing_cluster(&mut self) {
        self.cluster_startup = ClusterStartup::Verify;
    }

    /// 仅由隔离的首个 Gateway 显式开启，重启不能重复消费同一许可
    pub fn arm_empty_redis_recovery(&mut self, permit: &str) -> StoreResult<()> {
        let refused = || invalid("invalid or consumed empty Redis recovery permit");
        let (id, deadline) = permit.split_once('/').ok_or_else(refused)?;
        let deadline = deadline.parse::<u64>().map_err(|_| refused())?;
        let now = std::time::UNIX_EPOCH
            .elapsed()
            .map_err(|_| refused())?
            .as_secs();
        if cluster_id()?.as_deref() != Some(id)
            || !(1..=900).contains(&deadline.saturating_sub(now))
        {
            return Err(refused());
        }
        std::fs::File::create_new("/run/cpr-recovery/used").map_err(|_| refused())?;
        self.cluster_startup = ClusterStartup::Recover(deadline);
        Ok(())
    }
}

// 服务端同一原子操作内复核时限与整库空置，拒绝局部缺失和已有代次
const RESTORE_EMPTY: &str = r"
local remaining = tonumber(ARGV[2]) - tonumber(redis.call('TIME')[1])
if remaining <= 0 or remaining > 900 or redis.call('DBSIZE') ~= 0 then return 0 end
if redis.call('SET', KEYS[1], ARGV[1], 'NX') then return 1 end
return 0
";

pub(crate) async fn namespace(
    id: Option<&str>,
    pool: &PgPool,
    redis: &ConnectionManager,
    timezone: DeploymentTimeZone,
    read_only: bool,
    startup: ClusterStartup,
) -> StoreResult<(String, Option<CoordinationMarker>)> {
    let guarded = startup != ClusterStartup::Normal;
    if guarded && (read_only || id.is_none()) {
        return Err(invalid("guarded startup requires a clustered gateway"));
    }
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
    let prefix = format!("{PREFIX}-{id}");
    if !read_only && !guarded {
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
    let mut tx = if guarded {
        pool.begin_with("BEGIN READ ONLY").await
    } else {
        pool.begin().await
    }
    .map_err(|err| postgres_unavailable("begin cluster check", err))?;
    let (bound, zone, generation, initialized): (String, String, String, bool) =
        sqlx::query_as(
            "select cluster_id, cluster_timezone, coordination_generation::text, coordination_initialized
             from runtime_settings where id = 1 and cluster_id is not null",
        )
        .fetch_optional(&mut *tx)
        .await
        .map_err(|err| postgres_unavailable("read cluster identity", err))?
        .ok_or_else(|| invalid("cluster is not initialized"))?;
    if bound != id || zone != timezone.name() {
        return Err(invalid(
            "CPR_CLUSTER_ID or host.timezone does not match this database",
        ));
    }
    let mut connection = redis.clone();
    let marker = CoordinationMarker {
        key: format!("{prefix}:coordination:v1"),
        generation,
    };
    // 只有第一次初始化协调标记需要串行化，已绑定的副本不占用配置行锁
    if guarded && !initialized {
        return Err(invalid("guarded startup requires an initialized cluster"));
    }
    if let ClusterStartup::Recover(deadline) = startup {
        let restored = redis::cmd("EVAL")
            .arg(RESTORE_EMPTY)
            .arg(1)
            .arg(&marker.key)
            .arg(&marker.generation)
            .arg(deadline)
            .query_async::<i64>(&mut connection)
            .await
            .map_err(|_| invalid("unknown Redis recovery result; verify before restarting"))?;
        if restored != 1 {
            return Err(invalid(
                "Redis recovery refused; verify target and deadline",
            ));
        }
    } else if !initialized && !read_only {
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
    if startup == ClusterStartup::Verify {
        match marker.check(&mut connection).await? {
            MarkerState::Same => {}
            MarkerState::Missing => {
                return Err(StoreError::NotFound {
                    entity: "coordination marker",
                    id: "current".to_owned(),
                    source: None,
                });
            }
            MarkerState::Different => {
                return Err(StoreError::Conflict {
                    entity: "coordination marker",
                    id: "current".to_owned(),
                    kind: crate::ConflictKind::StaleRevision,
                    source: None,
                });
            }
        }
    } else {
        marker.verify(&mut connection).await?;
    }
    tx.commit()
        .await
        .map_err(|err| postgres_unavailable("finish cluster check", err))?;
    Ok((prefix, Some(marker)))
}
