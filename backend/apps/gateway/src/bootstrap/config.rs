//! 网关顶层配置的加载、路径解析与跨模块参数校验

use gateway_host::{ConfigError, HostConfig, LoadableConfig};
use serde::Deserialize;

const CONFIG_SCHEMA_VERSION: u32 = 1;

#[derive(Deserialize)]
struct MigrationJob {
    schema_version: u32,
    store: gateway_store::MigrationConfig,
}

impl LoadableConfig for MigrationJob {
    const EXTERNAL_SECTIONS: &'static [&'static str] = &[
        "services",
        "host",
        "admin",
        "client",
        "api",
        "openai",
        "store.redis",
        "store.pool",
    ];

    fn resolve_and_validate(&mut self, _: &std::path::Path) -> Result<(), ConfigError> {
        validate_schema(self.schema_version)
    }
}

pub fn migration_config() -> Result<gateway_store::MigrationConfig, ConfigError> {
    Ok(gateway_host::load_config::<MigrationJob>()?.store)
}

#[derive(Deserialize)]
struct ClusterJob {
    schema_version: u32,
    host: ClusterHost,
    store: gateway_store::ClusterConfig,
}

#[derive(Deserialize)]
struct ClusterHost {
    #[serde(default)]
    timezone: gateway_core::time::DeploymentTimeZone,
}

impl LoadableConfig for ClusterJob {
    const EXTERNAL_SECTIONS: &'static [&'static str] = &[
        "services",
        "admin",
        "client",
        "api",
        "openai",
        "host.listen",
        "host.logging",
        "host.runtime_data_dir",
        "host.system_update",
        "host.worker_shutdown_timeout_seconds",
    ];

    fn resolve_and_validate(&mut self, _: &std::path::Path) -> Result<(), ConfigError> {
        validate_schema(self.schema_version)
    }
}

pub fn cluster_config() -> Result<gateway_store::ClusterConfig, ConfigError> {
    let job = gateway_host::load_config::<ClusterJob>()?;
    Ok(job.store.with_timezone(job.host.timezone))
}

fn validate_schema(version: u32) -> Result<(), ConfigError> {
    if version != CONFIG_SCHEMA_VERSION {
        return Err(ConfigError::InvalidField("schema_version"));
    }
    Ok(())
}

/// 顶层配置只组合各包拥有的配置段，不解释任何业务字段
/// 各启动配置忽略未知字段，允许升级时保留旧配置；已知字段仍按类型和业务约束校验
#[derive(Debug, Deserialize)]
pub struct GatewayConfig {
    schema_version: u32,
    pub(super) host: HostConfig,
    pub(super) store: gateway_store::StoreConfig,
    pub(super) admin: gateway_admin::AdminConfig,
    #[serde(default)]
    pub(super) client: gateway_admin::ClientConfig,
    pub(super) api: gateway_api::ApiConfig,
    #[serde(default)]
    pub(super) openai: provider_openai::OpenAiConfig,
}

impl LoadableConfig for GatewayConfig {
    const EXTERNAL_SECTIONS: &'static [&'static str] = &["services"];

    fn resolve_and_validate(&mut self, source_dir: &std::path::Path) -> Result<(), ConfigError> {
        validate_schema(self.schema_version)?;
        self.api
            .resolve_and_validate(source_dir)
            .map_err(|_| ConfigError::InvalidField("api"))?;
        self.host
            .resolve_and_validate(source_dir, &self.api.asset_directory)?;
        let runtime_data_dir = self.host.runtime_data_dir().to_path_buf();
        self.store
            .resolve_and_validate(&runtime_data_dir)
            .map_err(|_| ConfigError::InvalidField("store"))?;
        self.admin
            .resolve_and_validate(source_dir)
            .map_err(|_| ConfigError::InvalidField("admin"))?;
        self.client
            .resolve_and_validate(source_dir)
            .map_err(|_| ConfigError::InvalidField("client"))?;
        self.openai
            .resolve_and_validate(&runtime_data_dir)
            .map_err(|_| ConfigError::InvalidField("openai"))?;
        Ok(())
    }
}
