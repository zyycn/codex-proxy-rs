//! 启动模式共享的基础设施与 Provider 组装，不启动 HTTP 或 Worker

use std::sync::Arc;

use gateway_admin::model::AdminError;
use gateway_admin::ports::provider::ProviderAdminRegistry;
use gateway_core::{engine::provider::ProviderRegistry, time::DeploymentTimeZone};
use gateway_host::{HostBundle, HostConfig, outbound::HttpClient};
use gateway_plugin_runtime::{PackageLimits, PluginRuntimeConfig, RpcLimits};
use gateway_store::{StoreBundle, StoreConfig};

use super::BootstrapError;

pub(super) enum Mode {
    Server,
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
        host: HostConfig,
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
        };
        let host = match mode {
            Mode::Server => gateway_host::initialize(host).await?,
            Mode::Command | Mode::Help => gateway_host::initialize_command_line(host).await?,
        };
        host.report_startup_ready("Host");
        let store = match mode {
            Mode::Server => gateway_store::initialize(store).await?,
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
    pub(super) workers: Vec<gateway_core::task::WorkerContribution>,
    pub(super) core: ProviderRegistry,
    pub(super) admin: ProviderAdminRegistry,
    pub(super) peer: gateway_admin::PeerUpstreamBundle,
}

impl Providers {
    pub(super) async fn initialize(
        config: provider_openai::OpenAiConfig,
        environment: &Environment,
    ) -> Result<Self, BootstrapError> {
        let ports = environment.store.provider_ports();
        let upstream_reader = Arc::new(gateway_core::account::UpstreamInfoReader::default());
        let openai = provider_openai::initialize(
            config.with_timezone(environment.timezone),
            ports.clone(),
            upstream_reader.clone(),
        )
        .await?;
        environment.host.report_startup_ready("OpenAI Provider");
        let antigravity = provider_antigravity::initialize(
            ports.clone(),
            environment.host.runtime_data_dir().join("antigravity"),
        )
        .await?;
        environment
            .host
            .report_startup_ready("Antigravity Provider");
        let xai = provider_xai::initialize(ports, environment.timezone).await?;
        environment.host.report_startup_ready("xAI Provider");
        let bundles = [openai, xai, antigravity];
        let admin = ProviderAdminRegistry::new(bundles.iter().map(|bundle| bundle.admin.clone()))
            .map_err(|_| AdminError::invalid("Provider 管理身份或能力重复注册"))?;
        let core = ProviderRegistry::new(bundles.iter().map(|bundle| bundle.core.clone()))?
            .with_privacy_compiler(admin.privacy_compiler());
        let workers = bundles
            .into_iter()
            .flat_map(|bundle| bundle.workers)
            .collect();
        let peer = gateway_admin::initialize_peer_upstream(
            environment.store.provider_ports().accounts(),
            &admin,
            Arc::new(gateway_host::peer::HttpPeerTransport::with_client_builder(
                provider_openai::build_reqwest_client_with_custom_ca,
            )),
        )
        .map_err(|_| AdminError::invalid("互联后台任务配置无效"))?;
        upstream_reader
            .bind(&peer.scheduling_source())
            .map_err(|_| AdminError::invalid("互联观测端口重复绑定"))?;
        Ok(Self {
            peer,
            workers,
            core,
            admin,
        })
    }
}
