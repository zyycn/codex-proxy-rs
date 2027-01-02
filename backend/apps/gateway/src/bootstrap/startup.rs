//! 启动模式共享的基础设施与 Provider 组装，不启动 HTTP 或 Worker

use std::sync::Arc;

use gateway_admin::model::AdminError;
use gateway_admin::ports::provider::{BuiltinProviders, ProviderAdminRegistry};
use gateway_core::{engine::provider::ProviderRegistry, time::DeploymentTimeZone};
use gateway_host::{ConfigError, HostBundle, HostConfig, outbound::HttpClient};
use gateway_plugin_runtime::{PackageLimits, PluginRuntimeConfig, RpcLimits};
use gateway_store::{StoreBundle, StoreConfig};

use super::{BootstrapError, Role};

pub(super) enum Mode {
    Server(Role),
    Command,
    Help,
}

pub(super) struct Environment {
    pub(super) host: HostBundle,
    pub(super) store: StoreBundle,
    pub(super) timezone: DeploymentTimeZone,
    pub(super) plugin_config: PluginRuntimeConfig,
    pub(super) plugin_http: Arc<HttpClient>,
}

impl Environment {
    pub(super) async fn initialize(
        mut host: HostConfig,
        store: StoreConfig,
        mode: Mode,
    ) -> Result<Self, BootstrapError> {
        let timezone = host.timezone;
        let store = store.with_timezone(timezone);
        // 插件兼容检查只需本地运行版本，管理端版本查询还会等待远端发行服务
        let plugin_config = PluginRuntimeConfig {
            cache_directory: host.runtime_data_dir().join("plugins"),
            host_version: host.system_update.running_version()?,
            package_limits: PackageLimits::default(),
            rpc_limits: RpcLimits::default(),
            restart_circuit: Default::default(),
            // CLI 可与单机服务同时访问实例，仍须参与服务端迁移互斥
            shared_calls: !matches!(mode, Mode::Server(Role::All)),
        };
        let host = match mode {
            Mode::Server(role) => {
                if role != Role::All {
                    host.system_update.deployment_mode = "cluster".to_owned();
                }
                gateway_host::initialize(host).await?
            }
            Mode::Command | Mode::Help => gateway_host::initialize_command_line(host).await?,
        };
        host.report_startup_ready("Host");
        let store = store.with_instance_id(host.instance_id());
        let store = match mode {
            Mode::Server(_) => gateway_store::initialize(store).await?,
            Mode::Command => gateway_store::initialize_command_line(store).await?,
            Mode::Help => gateway_store::initialize_read_only(store).await?,
        };
        host.report_startup_ready("Store");
        let plugin_http = Arc::new(HttpClient::new()?);
        Ok(Self {
            host,
            store,
            timezone,
            plugin_config,
            plugin_http,
        })
    }
}

pub(super) struct Providers {
    pub(super) relay: Option<Arc<gateway_host::SocketRelay>>,
    pub(super) workers: Vec<gateway_core::task::WorkerContribution>,
    pub(super) core: ProviderRegistry,
    pub(super) admin: ProviderAdminRegistry,
    pub(super) peer: gateway_admin::PeerUpstreamBundle,
}

impl Providers {
    pub(super) async fn initialize(
        config: provider_openai::OpenAiConfig,
        environment: &Environment,
        role: Option<Role>,
    ) -> Result<Self, BootstrapError> {
        let ports = environment.store.provider_ports();
        let upstream_reader = Arc::new(gateway_core::account::UpstreamInfoReader::default());
        let mut config = config.with_timezone(environment.timezone);
        let cluster_id = gateway_store::cluster_id()?;
        if cluster_id.is_some() {
            let path = std::env::var_os("CPR_IDENTITY_SECRET_FILE")
                .filter(|path| !path.is_empty())
                .ok_or(ConfigError::InvalidEnvironment("CPR_IDENTITY_SECRET_FILE"))?;
            config = config.with_shared_identity(path.into());
        }
        let mut relay = None;
        let openai = if role == Some(Role::Gateway) {
            let (cluster, directory) = cluster_id
                .zip(environment.store.socket_directory.clone())
                .ok_or(ConfigError::InvalidEnvironment("CPR_CLUSTER_ID"))?;
            let gateway = gateway_host::SocketRelay::bind(
                gateway_host::config::GatewayRelayConfig::from_env(cluster).await?,
                environment.host.instance_id(),
                environment.host.connection_lifecycle(),
                directory,
            )
            .await
            .map_err(BootstrapError::SocketRelay)?;
            let pool = Arc::new(
                provider_openai::transport::CodexWebSocketPool::default()
                    .with_relay(gateway.clone()),
            );
            gateway.clone().serve(pool.clone());
            relay = Some(gateway);
            provider_openai::initialize_with_pool(
                config,
                ports.clone(),
                upstream_reader.clone(),
                pool,
            )
            .await?
        } else if let Some(directory) = environment.store.socket_directory.clone() {
            let pool = provider_openai::transport::CodexWebSocketPool::default()
                .with_proxy_budget(directory);
            provider_openai::initialize_with_pool(
                config,
                ports.clone(),
                upstream_reader.clone(),
                Arc::new(pool),
            )
            .await?
        } else {
            provider_openai::initialize(config, ports.clone(), upstream_reader.clone()).await?
        };
        environment.host.report_startup_ready("OpenAI Provider");
        let antigravity = provider_antigravity::initialize(
            ports.clone(),
            environment.host.runtime_data_dir().join("antigravity"),
            environment.timezone,
        )
        .await?;
        environment
            .host
            .report_startup_ready("Antigravity Provider");
        let xai = provider_xai::initialize(ports, environment.timezone).await?;
        environment.host.report_startup_ready("xAI Provider");
        let bundles = BuiltinProviders {
            openai,
            xai,
            antigravity,
        }
        .into_bundles()
        .map_err(|_| AdminError::invalid("Provider 注册名与数据面或管理面身份不一致"))?;
        let admin = ProviderAdminRegistry::new(bundles.iter().map(|bundle| bundle.admin.clone()))
            .map_err(|_| AdminError::invalid("Provider 管理身份或能力重复注册"))?;
        let core = ProviderRegistry::new(bundles.iter().map(|bundle| bundle.core.clone()))?
            .with_privacy_compiler(admin.privacy_compiler());
        let workers = bundles
            .into_iter()
            .flat_map(|bundle| bundle.workers)
            .collect();
        let accounts = environment.store.provider_ports().accounts();
        let peer = gateway_admin::initialize_peer_upstream(
            accounts.clone(),
            &admin,
            Arc::new(gateway_host::peer::HttpPeerTransport::with_client_builder(
                accounts.outbound_policy(),
                provider_openai::build_reqwest_client_with_custom_ca,
            )),
        )
        .map_err(|_| AdminError::invalid("互联后台任务配置无效"))?;
        upstream_reader
            .bind(&peer.scheduling_source())
            .map_err(|_| AdminError::invalid("互联观测端口重复绑定"))?;
        Ok(Self {
            peer,
            relay,
            workers,
            core,
            admin,
        })
    }
}
