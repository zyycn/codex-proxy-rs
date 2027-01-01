//! 插件 Runtime 的组装与回调资源持有；服务和命令模式复用同一组管理端口

use std::sync::Arc;

use gateway_admin::{
    model::AdminError,
    ports::{
        plugin_accounts::PluginAccountAccess, plugin_client_keys::PluginClientKeyAccess,
        plugin_resources::PluginResourceAccess, provider::ProviderAdminRegistry,
        proxy::PluginProxyAccess,
    },
};
use gateway_core::runtime::{RuntimeSnapshotHandle, SnapshotControl};
use gateway_plugin_runtime::{PluginRuntime, PluginRuntimeConfig};

// 必须在调用方仍持有 Core 和回调资源时异步关闭，不能先退出该作用域再清理
macro_rules! or_shutdown {
    ($runtime:expr, $result:expr) => {
        match $result {
            Ok(value) => value,
            Err(error) => {
                $runtime.shutdown().await;
                return Err(error.into());
            }
        }
    };
}

pub(super) use or_shutdown;

pub(super) struct ManagementPorts {
    // Runtime 保存 Weak；组合根持有这些 Arc，直到插件全部关闭
    pub(super) accounts: Arc<dyn PluginAccountAccess>,
    backup: Arc<gateway_admin::BackupExporter>,
    keys: Arc<dyn PluginClientKeyAccess>,
    resources: Arc<dyn PluginResourceAccess>,
    proxies: Arc<dyn PluginProxyAccess>,
}

impl ManagementPorts {
    pub(super) fn new(
        store: &gateway_store::StoreBundle,
        providers: ProviderAdminRegistry,
        snapshot: Arc<dyn SnapshotControl>,
        upstream_info: Arc<dyn gateway_admin::ports::peer::PeerUpstreamService>,
    ) -> Self {
        let ports = store.admin_ports();
        Self {
            backup: Arc::new(gateway_admin::BackupExporter::new(
                ports.backup().dump(),
                ports.auth(),
            )),
            proxies: gateway_admin::initialize_plugin_proxies(ports.proxies()),
            accounts: gateway_admin::initialize_plugin_accounts(
                providers.clone(),
                ports.accounts(),
                snapshot.clone(),
                Some(upstream_info),
            ),
            keys: gateway_admin::initialize_plugin_client_keys(
                providers,
                ports.client_keys(),
                snapshot.clone(),
            ),
            resources: gateway_admin::initialize_plugin_resources(
                ports.plugin_resources(),
                snapshot,
            ),
        }
    }

    pub(super) fn bind(&self, runtime: &PluginRuntime) -> Result<(), AdminError> {
        runtime.bind_backup(&self.backup)?;
        runtime.bind_account_ports(&self.accounts)?;
        runtime.bind_proxy_ports(&self.proxies)?;
        runtime.bind_client_key_ports(&self.keys)?;
        runtime.bind_resource_ports(&self.resources)
    }
}

pub(super) fn service_middleware(
    snapshots: RuntimeSnapshotHandle,
    runtime: &PluginRuntime,
) -> gateway_admin::public_service::PlanSource {
    let middleware = runtime.execution_registry();
    Arc::new(move || {
        let snapshot = snapshots.snapshot_for_diagnostics()?;
        middleware.middleware(snapshot.extensions()?)
    })
}

pub(super) fn prepare_plugins(
    store: &gateway_store::StoreBundle,
    config: PluginRuntimeConfig,
    http: Arc<gateway_host::outbound::HttpClient>,
) -> Arc<PluginRuntime> {
    let ports = store.provider_ports();
    Arc::new(
        PluginRuntime::new(
            store.admin_ports().plugins(),
            store.admin_ports().plugin_state(),
            config,
            http,
            Arc::new(gateway_host::process::ProcessSupervisor::default()),
        )
        .with_provider_ports(
            ports.leases(),
            ports.session_affinity(),
            ports.cooldowns(),
            ports.accounts().outbound_policy(),
        )
        .with_oauth_pending(ports.oauth_pending()),
    )
}
