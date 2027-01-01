//! Store 启动配置、环境变量解析与校验

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use super::*;

pub(crate) const DATABASE_URL_ENV: &str = "CPR_DATABASE_URL";
pub(crate) const REDIS_URL_ENV: &str = "CPR_REDIS_URL";
pub(crate) const DATABASE_PASSWORD_ENV: &str = "CPR_DATABASE_PASSWORD";
pub(crate) const REDIS_PASSWORD_ENV: &str = "CPR_REDIS_PASSWORD";
pub(crate) const POSTGRES_STATEMENT_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const POSTGRES_LOCK_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const POSTGRES_IDLE_TRANSACTION_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const POSTGRES_HEALTH_ATTEMPT_TIMEOUT: Duration = Duration::from_millis(450);
pub(crate) const POSTGRES_HEALTH_RETRY_DELAY: Duration = Duration::from_millis(50);

/// Store 自己拥有并校验的启动配置
#[derive(Clone, Deserialize)]
pub struct StoreConfig {
    #[serde(skip)]
    pub(crate) timezone: gateway_core::time::DeploymentTimeZone,
    pub(crate) database: StoreConnectionConfig,
    pub(crate) redis: StoreConnectionConfig,
    #[serde(default)]
    pub(crate) pool: StorePoolConfig,
    #[serde(skip)]
    pub(crate) instance_id: Option<String>,
    #[serde(skip)]
    backup_staging_dir: PathBuf,
}

/// PostgreSQL 连接池预算；acquire 超时决定池耗尽时快速失败而非排队积压
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct StorePoolConfig {
    pub max_connections: u32,
    pub acquire_timeout_seconds: u64,
    pub observability_timeout_seconds: u64,
    pub analytics_projection_work_mem_mb: Option<u32>,
}

impl Default for StorePoolConfig {
    fn default() -> Self {
        Self {
            max_connections: 20,
            acquire_timeout_seconds: 5,
            observability_timeout_seconds: 120,
            analytics_projection_work_mem_mb: None,
        }
    }
}

impl StorePoolConfig {
    pub(crate) fn validate(&self) -> StoreResult<()> {
        // PostgreSQL 以有符号 32 位的 kB 保存 work_mem，配置按整 MB 填写
        const MAX_WORK_MEM_MB: u32 = i32::MAX as u32 / 1024;
        if self.max_connections < 2 || self.acquire_timeout_seconds == 0 {
            return Err(StoreError::InvalidData {
                source: None,
                entity: "store config",
                message:
                    "pool.max_connections must be at least 2 and acquire timeout must be positive"
                        .to_owned(),
            });
        }
        if self.observability_timeout_seconds == 0
            || self.observability_timeout().as_millis() > i32::MAX as u128
        {
            return Err(StoreError::InvalidData {
                source: None,
                entity: "store config",
                message: "pool.observability_timeout_seconds must be positive and fit PostgreSQL statement_timeout".to_owned(),
            });
        }
        if self
            .analytics_projection_work_mem_mb
            .is_some_and(|mb| !(1..=MAX_WORK_MEM_MB).contains(&mb))
        {
            return Err(StoreError::InvalidData {
                source: None,
                entity: "store config",
                message: format!(
                    "pool.analytics_projection_work_mem_mb must be between 1 and {MAX_WORK_MEM_MB}"
                ),
            });
        }
        Ok(())
    }

    pub(crate) const fn observability_timeout(self) -> Duration {
        Duration::from_secs(self.observability_timeout_seconds)
    }

    /// 管理观测查询可并发占用的连接数；始终为数据面保留约 20% 的池容量
    #[must_use]
    pub const fn observability_max_connections(self) -> u32 {
        self.max_connections - self.max_connections.div_ceil(5)
    }

    pub(crate) const fn acquire_timeout(self) -> Duration {
        Duration::from_secs(self.acquire_timeout_seconds)
    }
}

impl StoreConfig {
    #[must_use]
    pub fn with_instance_id(mut self, instance_id: &str) -> Self {
        self.instance_id = Some(instance_id.to_owned());
        self
    }

    #[must_use]
    pub fn with_timezone(mut self, timezone: gateway_core::time::DeploymentTimeZone) -> Self {
        self.timezone = timezone;
        self
    }

    pub fn resolve_and_validate(&mut self, runtime_data_dir: &Path) -> StoreResult<()> {
        if runtime_data_dir.as_os_str().is_empty() {
            return Err(StoreError::InvalidData {
                source: None,
                entity: "store config",
                message: "runtime_data_dir must not be empty".to_owned(),
            });
        }
        self.backup_staging_dir = runtime_data_dir.join("backup-staging");
        self.validate_resolved()
    }

    pub(crate) fn resolve_connections(&mut self) -> StoreResult<()> {
        self.database.resolve_database()?;
        if let Some(url) = optional_environment_value(REDIS_URL_ENV)? {
            self.redis.url = url;
        }
        if let Some(password) = optional_environment_value(REDIS_PASSWORD_ENV)? {
            self.redis.password = password;
        }
        self.redis.validate("redis")?;
        self.pool.validate()
    }

    pub(crate) fn validate_resolved(&mut self) -> StoreResult<()> {
        self.resolve_connections()?;
        if self.backup_staging_dir.as_os_str().is_empty() {
            return Err(StoreError::InvalidData {
                source: None,
                entity: "store config",
                message: "runtime_data_dir was not resolved".to_owned(),
            });
        }
        Ok(())
    }

    pub(crate) fn database_url(&self) -> StoreResult<String> {
        self.database.connection_url("database")
    }

    pub(crate) async fn connect_redis(
        &self,
    ) -> StoreResult<(::redis::Client, ::redis::aio::ConnectionManager)> {
        let client = ::redis::Client::open(self.redis.connection_url("redis")?)
            .map_err(|source| redis_unavailable("create Redis client", source))?;
        let connection = client
            .get_connection_manager()
            .await
            .map_err(|source| redis_unavailable("connect Redis manager", source))?;
        Ok((client, connection))
    }

    /// 返回由统一运行数据根目录派生的备份暂存目录
    #[must_use]
    pub fn backup_staging_dir(&self) -> &Path {
        &self.backup_staging_dir
    }
}

pub(crate) fn optional_environment_value(name: &'static str) -> StoreResult<Option<String>> {
    match std::env::var(name) {
        Ok(value) if value.trim().is_empty() => Err(StoreError::InvalidData {
            source: None,
            entity: "store config",
            message: format!("environment variable {name} is empty"),
        }),
        Ok(value) => Ok(Some(value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(StoreError::InvalidData {
            source: None,
            entity: "store config",
            message: format!("environment variable {name} is not Unicode"),
        }),
    }
}

impl fmt::Debug for StoreConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StoreConfig")
            .field("database", &"[REDACTED]")
            .field("redis", &"[REDACTED]")
            .field("pool", &self.pool)
            .finish()
    }
}

#[derive(Clone, Deserialize)]
pub(crate) struct StoreConnectionConfig {
    pub(crate) url: String,
    pub(crate) password: String,
}

/// 全量迁移供单机、初始化及停流升级使用，滚动迁移仅允许显式兼容的下一批变更
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MigrationMode {
    Full,
    Rolling,
}

/// 只读检查给出数据库与当前程序的关系，不判断部署中其他实例或插件的兼容性
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrationCheck {
    Current { version: i64 },
    Rolling { database: i64, target: i64 },
    Rollback { database: i64, target: i64 },
}

/// 迁移 Job 不需要 Redis、备份目录和运行时连接池
#[derive(Deserialize)]
pub struct MigrationConfig {
    database: StoreConnectionConfig,
}

impl MigrationConfig {
    fn database_url(mut self) -> StoreResult<String> {
        self.database.resolve_database()?;
        self.database.connection_url("database")
    }

    pub async fn check(self) -> StoreResult<MigrationCheck> {
        let pool =
            postgres::connect_read_only(&self.database_url()?, StorePoolConfig::default()).await?;
        postgres::check_migrations(&pool).await
    }

    pub async fn migrate(self, mode: MigrationMode) -> StoreResult<()> {
        postgres::migrate(&self.database_url()?, mode).await?;
        Ok(())
    }
}

impl StoreConnectionConfig {
    fn resolve_database(&mut self) -> StoreResult<()> {
        if let Some(url) = optional_environment_value(DATABASE_URL_ENV)? {
            self.url = url;
        }
        if let Some(password) = optional_environment_value(DATABASE_PASSWORD_ENV)? {
            self.password = password;
        }
        self.validate("database")
    }

    fn validate(&self, field: &'static str) -> StoreResult<()> {
        require_nonempty("store config", field, &self.url)?;
        // 托管存储的具体密码策略由服务端约束，客户端共用长度与控制字符边界
        if !(16..=128).contains(&self.password.len())
            || self.password.chars().any(char::is_control)
            || self.password.trim().is_empty()
        {
            return Err(StoreError::InvalidData {
                source: None,
                entity: "store config",
                message: format!(
                    "{field}.password must be 16 to 128 bytes, not blank, without control characters"
                ),
            });
        }
        self.connection_url(field).map(|_| ())
    }

    fn connection_url(&self, field: &'static str) -> StoreResult<String> {
        let mut url = url::Url::parse(&self.url).map_err(|_| StoreError::InvalidData {
            source: None,
            entity: "store config",
            message: format!("{field}.url is invalid"),
        })?;
        if url.password().is_some() {
            return Err(StoreError::InvalidData {
                source: None,
                entity: "store config",
                message: format!("{field}.url must not contain a password"),
            });
        }
        // set_password 保留已有百分号序列，先转义字面量 %，避免驱动解码后改变原始密码
        url.set_password(Some(&self.password.replace('%', "%25")))
            .map_err(|()| StoreError::InvalidData {
                source: None,
                entity: "store config",
                message: format!("{field}.url cannot carry credentials"),
            })?;
        Ok(url.to_string())
    }
}
