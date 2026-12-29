//! 配置文件发现、反序列化与 Host-owned 配置校验

use std::env;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use tracing_subscriber::EnvFilter;

use crate::{ConfigError, system_update::SystemUpdateConfig};

const CONFIG_RELATIVE_PATH: &str = "deploy/config.yaml";
const SERVER_HOST_ENV: &str = "CPR_SERVER_HOST";
const SERVER_PORT_ENV: &str = "CPR_SERVER_PORT";

/// 由组装根实现的顶层配置契约
///
/// Host 只负责找到和解析文件；每个包的字段解释与相对路径解析
/// 由顶层配置委托给对应的包完成
pub trait LoadableConfig: DeserializeOwned {
    /// 同一配置文件中由其他工具消费的顶层配置段
    const EXTERNAL_SECTIONS: &'static [&'static str] = &[];

    fn resolve_and_validate(&mut self, source_dir: &Path) -> Result<(), ConfigError>;
}

/// 从当前目录或父目录中的 `deploy/config.yaml` 加载顶层配置
pub fn load_config<T: LoadableConfig>() -> Result<T, ConfigError> {
    let current = env::current_dir().map_err(|_| ConfigError::CurrentDirectory)?;
    let path = discover_config_path(&current)?;
    let source_dir = path.parent().ok_or(ConfigError::InvalidConfigPath)?;
    let document = config::Config::builder()
        .add_source(config::File::from(path.as_path()).required(true))
        .build()
        .map_err(|_| ConfigError::InvalidDocument { path: path.clone() })?;
    let mut unused = std::collections::BTreeSet::new();
    let mut ignored = |field: serde_ignored::Path<'_>| {
        unused.insert(field.to_string());
    };
    let mut value: T =
        serde_path_to_error::deserialize(serde_ignored::Deserializer::new(document, &mut ignored))
            .map_err(|error| match missing_config_field(error.inner()) {
                Some(field) => ConfigError::MissingField {
                    path: path.clone(),
                    field,
                },
                None => ConfigError::InvalidValue {
                    path: path.clone(),
                    field: error.path().to_string(),
                },
            })?;
    // 此时日志尚未初始化；只报告字段路径，不回显可能包含凭据的配置值
    for field in unused {
        if !T::EXTERNAL_SECTIONS.contains(&field.as_str()) {
            eprintln!("[警告] 已忽略未知配置字段 {field:?}");
        }
    }
    value.resolve_and_validate(source_dir)?;
    Ok(value)
}

fn missing_config_field(error: &config::ConfigError) -> Option<String> {
    match error {
        config::ConfigError::NotFound(field) => Some(field.clone()),
        config::ConfigError::At { error, key, .. } => missing_config_field(error).map(|field| {
            key.as_ref()
                .map_or_else(|| field.clone(), |key| format!("{key}.{field}"))
        }),
        _ => None,
    }
}

/// Host 唯一拥有的进程配置
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct HostConfig {
    #[serde(default)]
    pub timezone: gateway_core::time::DeploymentTimeZone,
    pub listen: ListenConfig,
    pub runtime_data_dir: PathBuf,
    pub logging: LoggingConfig,
    #[serde(default)]
    pub system_update: SystemUpdateConfig,
    #[serde(default = "default_worker_shutdown_timeout_seconds")]
    pub worker_shutdown_timeout_seconds: u64,
}

impl HostConfig {
    /// 解析 Host 配置；在线更新默认沿用已解析的 API 静态资源目录
    pub fn resolve_and_validate(
        &mut self,
        source_dir: &Path,
        asset_directory: &Path,
    ) -> Result<(), ConfigError> {
        if let Some(host) = optional_environment_value(SERVER_HOST_ENV)? {
            self.listen.host = host;
        }
        if let Some(port) = optional_environment_value(SERVER_PORT_ENV)? {
            self.listen.port = port
                .parse::<u16>()
                .ok()
                .filter(|port| *port > 0)
                .ok_or(ConfigError::InvalidEnvironment(SERVER_PORT_ENV))?;
        }
        if self.listen.host.trim().is_empty() {
            return Err(ConfigError::InvalidField("host.listen.host"));
        }
        if self.listen.port == 0 {
            return Err(ConfigError::InvalidField("host.listen.port"));
        }
        if self.worker_shutdown_timeout_seconds == 0 {
            return Err(ConfigError::InvalidField(
                "host.worker_shutdown_timeout_seconds",
            ));
        }
        if self.runtime_data_dir.as_os_str().is_empty() {
            return Err(ConfigError::InvalidField("host.runtime_data_dir"));
        }
        resolve_relative_path(source_dir, &mut self.runtime_data_dir);
        self.logging.resolve_and_validate(source_dir)?;
        self.system_update.resolve_and_validate(
            source_dir,
            &self.runtime_data_dir,
            asset_directory,
        )?;
        Ok(())
    }

    #[must_use]
    pub fn runtime_data_dir(&self) -> &Path {
        &self.runtime_data_dir
    }

    #[must_use]
    pub const fn worker_shutdown_timeout(&self) -> Duration {
        Duration::from_secs(self.worker_shutdown_timeout_seconds)
    }
}

/// HTTP 监听地址
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ListenConfig {
    pub host: String,
    pub port: u16,
}

/// Gateway 内部委托通道，监听地址和其他实例实际连接的地址可以不同
#[derive(Debug)]
pub struct GatewayRelayConfig {
    pub(crate) cluster: String,
    pub(crate) tls_dir: PathBuf,
    pub bind: SocketAddr,
    pub advertise: SocketAddr,
}

impl GatewayRelayConfig {
    /// 构造已解析的中继端点配置，并应用与环境加载相同的地址限制。
    pub fn new(
        cluster: String,
        tls_dir: PathBuf,
        bind: SocketAddr,
        advertise: SocketAddr,
    ) -> Result<Self, ConfigError> {
        if !valid_relay_address(&bind) {
            return Err(ConfigError::InvalidField("gateway_relay.bind"));
        }
        if !valid_relay_address(&advertise) || advertise.ip().to_canonical().is_unspecified() {
            return Err(ConfigError::InvalidField("gateway_relay.advertise"));
        }
        Ok(Self {
            cluster,
            tls_dir,
            bind,
            advertise,
        })
    }

    pub async fn from_env(cluster: String) -> Result<Self, ConfigError> {
        const BIND: &str = "CPR_CLUSTER_BIND";
        const ADVERTISE: &str = "CPR_CLUSTER_ADVERTISE";
        const TLS_DIR: &str = "CPR_GATEWAY_TLS_DIR";

        let bind = optional_environment_value(BIND)?
            .and_then(|value| value.parse::<SocketAddr>().ok())
            .filter(valid_relay_address)
            .ok_or(ConfigError::InvalidEnvironment(BIND))?;
        // 只在启动时解析本机的通告地址，不让对端在每次续接时重新解析服务名
        let advertise = if let Some(value) = optional_environment_value(ADVERTISE)? {
            let invalid = || ConfigError::InvalidEnvironment(ADVERTISE);
            let mut addresses = tokio::net::lookup_host(value)
                .await
                .map_err(|_| invalid())?;
            let address = addresses.next().ok_or_else(invalid)?;
            if !valid_relay_address(&address) || addresses.any(|other| other != address) {
                return Err(invalid());
            }
            address
        } else {
            bind
        };
        if advertise.ip().to_canonical().is_unspecified() {
            return Err(ConfigError::InvalidEnvironment(ADVERTISE));
        }
        let tls_dir =
            optional_environment_value(TLS_DIR)?.ok_or(ConfigError::InvalidEnvironment(TLS_DIR))?;
        Ok(Self {
            cluster,
            tls_dir: tls_dir.into(),
            bind,
            advertise,
        })
    }
}

fn valid_relay_address(address: &SocketAddr) -> bool {
    let ip = address.ip().to_canonical();
    address.port() != 0 && !ip.is_multicast() && ip != std::net::Ipv4Addr::BROADCAST
}

/// Host 结构化日志配置
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct LoggingConfig {
    pub level: String,
    pub stdout: bool,
    pub file: FileLoggingConfig,
    /// 将 OAuth 原始 AT/RT 写入独立恢复日志；默认关闭，沿用 file 的目录与保留期
    #[serde(default)]
    pub oauth_recovery: bool,
    /// 将完整请求原文写入独立诊断日志；默认关闭，因为内容包含凭据
    /// 请求报文的留存窗口由 request_dump_retention_days 独立控制
    #[serde(default)]
    pub request_dump: bool,
    /// 入口原始 HTTP 镜像从属于请求转储，默认随总开关开启
    #[serde(default = "default_request_dump_ingress")]
    pub request_dump_ingress: bool,
    /// 完整报文的最少保留天数；支持小数，每天按 24 小时换算，默认 1 天
    #[serde(default = "default_request_dump_retention_days")]
    pub request_dump_retention_days: f64,
}

fn default_request_dump_ingress() -> bool {
    true
}

fn default_file_retention_days() -> usize {
    7
}

fn default_log_queue_capacity() -> usize {
    4096
}

fn default_log_queue_size_mb() -> usize {
    64
}

fn default_request_dump_retention_days() -> f64 {
    1.0
}

impl LoggingConfig {
    pub(crate) fn has_file_output(&self) -> bool {
        self.file.enabled || self.oauth_recovery || self.request_dump
    }

    fn resolve_and_validate(&mut self, source_dir: &Path) -> Result<(), ConfigError> {
        EnvFilter::try_new(&self.level)
            .map_err(|_| ConfigError::InvalidField("host.logging.level"))?;
        if !self.stdout && !self.has_file_output() {
            return Err(ConfigError::InvalidField("host.logging"));
        }
        if self.file.directory.as_os_str().is_empty() {
            return Err(ConfigError::InvalidField("host.logging.file.directory"));
        }
        if self.file.retention_days == 0 {
            return Err(ConfigError::InvalidField(
                "host.logging.file.retention_days",
            ));
        }
        if self.file.max_file_size_mb == 0 {
            return Err(ConfigError::InvalidField(
                "host.logging.file.max_file_size_mb",
            ));
        }
        if self.file.async_rotation && !self.file.async_compression {
            return Err(ConfigError::InvalidField(
                "host.logging.file.async_rotation",
            ));
        }
        self.file.queue_limits()?;
        self.request_dump_retention()?;
        resolve_relative_path(source_dir, &mut self.file.directory);
        Ok(())
    }

    pub(crate) fn request_dump_retention(&self) -> Result<Duration, ConfigError> {
        Duration::try_from_secs_f64(self.request_dump_retention_days * 86_400.0)
            .ok()
            .filter(|duration| !duration.is_zero())
            .ok_or(ConfigError::InvalidField(
                "host.logging.request_dump_retention_days",
            ))
    }
}

/// Host 文件日志配置
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct FileLoggingConfig {
    pub enabled: bool,
    pub directory: PathBuf,
    /// 至少保留的完整天数，默认 7 天；文件数量不参与清理
    #[serde(default = "default_file_retention_days")]
    pub retention_days: usize,
    pub max_file_size_mb: u64,
    /// 每个文件通道独立计算普通额度，正在写入的记录也占用额度
    #[serde(default = "default_log_queue_capacity")]
    pub queue_capacity: usize,
    #[serde(default = "default_log_queue_size_mb")]
    pub queue_size_mb: usize,
    /// 由独立线程压缩已关闭的分片并清理过期文件
    #[serde(default)]
    pub async_compression: bool,
    /// 在归档前由独立线程按顺序同步已关闭的原始分片
    #[serde(default)]
    pub async_rotation: bool,
}

impl FileLoggingConfig {
    pub(crate) fn queue_limits(&self) -> Result<(usize, usize), ConfigError> {
        if self.queue_capacity == 0 {
            return Err(ConfigError::InvalidField(
                "host.logging.file.queue_capacity",
            ));
        }
        let bytes = self
            .queue_size_mb
            .checked_mul(1024 * 1024)
            .filter(|bytes| *bytes > 0)
            .ok_or(ConfigError::InvalidField("host.logging.file.queue_size_mb"))?;
        Ok((self.queue_capacity, bytes))
    }
}

fn optional_environment_value(name: &'static str) -> Result<Option<String>, ConfigError> {
    match env::var(name) {
        Ok(value) if value.trim().is_empty() => Err(ConfigError::InvalidEnvironment(name)),
        Ok(value) => Ok(Some(value)),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(env::VarError::NotUnicode(_)) => Err(ConfigError::InvalidEnvironment(name)),
    }
}

fn discover_config_path(start: &Path) -> Result<PathBuf, ConfigError> {
    start
        .ancestors()
        .map(|directory| directory.join(CONFIG_RELATIVE_PATH))
        .find(|candidate| candidate.is_file())
        .ok_or(ConfigError::ConfigFileNotFound)
}

fn resolve_relative_path(base: &Path, path: &mut PathBuf) {
    if path.is_relative() {
        *path = base.join(&*path);
    }
}

const fn default_worker_shutdown_timeout_seconds() -> u64 {
    30
}
