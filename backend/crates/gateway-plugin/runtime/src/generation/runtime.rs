//! 插件运行时配置、端口装配与整体关闭；候选和调用均复用同一状态

use super::{
    configuration::ValidationResources,
    diagnostics::PreparationDiagnostic,
    lifecycle::Generations,
    restart_circuit::{PluginRestartCircuitConfig, RestartCircuits},
    set::ExtensionIndexes,
};
use crate::{PackageLimits, RpcLimits, callback::PluginCallbackPorts};
use gateway_admin::{
    model::AdminError,
    ports::{
        plugin_accounts::PluginAccountAccess,
        plugin_client_keys::PluginClientKeyAccess,
        plugins::{PluginStateStore, PluginStore},
    },
};
use gateway_core::{
    account::ProviderAccountId,
    concurrency::ConcurrencyWaitQueue,
    engine::{
        authentication::{ClientIdentityPort, FrontendAuthenticationExtensionIndex},
        extensions::ExecutionExtensionIndex,
        nested::{AffinityLookupPort, NestedModelExecutionPort},
        observation::RequestObserverExtensionIndex,
        policy::RequestPolicyExtensionIndex,
    },
    provider_ports::{
        OAuthPendingFlowPort, ProviderConcurrencyPool, ProviderCooldownPort, ProviderLeasePort,
        ProviderSessionAffinityPort,
    },
};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex},
};

pub struct PluginRuntimeConfig {
    pub cache_directory: PathBuf,
    pub host_version: semver::Version,
    pub package_limits: PackageLimits,
    pub rpc_limits: RpcLimits,
    pub restart_circuit: PluginRestartCircuitConfig,
    /// 多进程调用需要在迁移前协调不同宿主持有的会话
    pub shared_calls: bool,
}

/// 装配宿主端口和代次间共享的资源，已发布集合由 Core 快照保活
pub struct PluginRuntime {
    pub(super) config: PluginRuntimeConfig,
    pub(super) store: Arc<dyn PluginStore>,
    pub(super) state: Arc<dyn PluginStateStore>,
    pub(super) callbacks: PluginCallbackPorts,
    pub(super) provider_capacity: Option<ProviderCapacity>,
    pub(super) oauth_pending: Option<Arc<dyn OAuthPendingFlowPort>>,
    pub(super) processes: Arc<gateway_host::process::ProcessSupervisor>,
    pub(super) restart_circuits: Arc<RestartCircuits>,
    pub(super) validation: ValidationResources,
    pub(super) generations: Generations,
    pub(super) extensions: ExtensionIndexes,
    pub(super) preparation_diagnostics: Mutex<BTreeMap<u64, PreparationDiagnostic>>,
}

pub(super) struct ProviderCapacity {
    pub(super) leases: Arc<dyn ProviderLeasePort>,
    pub(super) affinity: Arc<dyn ProviderSessionAffinityPort>,
    pub(super) outbound: gateway_core::account::AccountOutboundPolicy,
    pub(super) cooldowns: Arc<dyn ProviderCooldownPort>,
    pub(super) queue: Arc<ConcurrencyWaitQueue<ProviderAccountId>>,
}

impl PluginRuntime {
    #[must_use]
    pub fn new(
        store: Arc<dyn PluginStore>,
        state: Arc<dyn PluginStateStore>,
        config: PluginRuntimeConfig,
        http: Arc<gateway_host::outbound::HttpClient>,
        processes: Arc<gateway_host::process::ProcessSupervisor>,
    ) -> Self {
        Self {
            callbacks: PluginCallbackPorts::new(http, config.rpc_limits.maximum_callbacks),
            restart_circuits: RestartCircuits::new(config.restart_circuit),
            config,
            store,
            state,
            provider_capacity: None,
            oauth_pending: None,
            processes,
            validation: ValidationResources::default(),
            generations: Generations::default(),
            extensions: ExtensionIndexes::default(),
            preparation_diagnostics: Mutex::default(),
        }
    }

    #[must_use]
    pub fn with_provider_ports(
        mut self,
        leases: Arc<dyn ProviderLeasePort>,
        affinity: Arc<dyn ProviderSessionAffinityPort>,
        cooldowns: Arc<dyn ProviderCooldownPort>,
        outbound: gateway_core::account::AccountOutboundPolicy,
    ) -> Self {
        // 同一账号的旧流和新请求必须竞争同一个本地队位或集群队位
        let queue = Arc::new(leases.wait_queue(ProviderConcurrencyPool::Shared));
        self.provider_capacity = Some(ProviderCapacity {
            leases,
            affinity,
            cooldowns,
            outbound,
            queue,
        });
        self
    }

    #[must_use]
    pub fn with_oauth_pending(mut self, port: Arc<dyn OAuthPendingFlowPort>) -> Self {
        self.oauth_pending = Some(port);
        self
    }

    /// API 完成组装后绑定唯一内部 HTTP 分派端口；不持有服务端强引用
    pub fn bind_http(
        &self,
        dispatcher: &Arc<dyn gateway_core::engine::middleware::http::Dispatcher>,
    ) -> Result<(), AdminError> {
        self.callbacks.services.bind_http(dispatcher)
    }

    /// 读取当前发布设置，同时避免回调反向保活自身所在的插件集合
    pub fn bind_snapshots(
        &self,
        snapshots: &gateway_core::runtime::RuntimeSnapshotHandle,
    ) -> Result<(), AdminError> {
        self.callbacks.request_limits.bind(snapshots)
    }

    pub fn bind_services(
        &self,
        registry: &Arc<gateway_admin::public_service::Registry>,
    ) -> Result<(), AdminError> {
        self.callbacks.services.bind(registry)
    }

    pub fn bind_backup(
        &self,
        service: &Arc<gateway_admin::BackupExporter>,
    ) -> Result<(), AdminError> {
        self.callbacks
            .services
            .backup
            .set(crate::callback::backup::BackupPort::new(service))
            .map_err(|_| AdminError::conflict("备份导出端口已经绑定"))
    }

    pub fn bind_usage_queries(
        &self,
        service: &Arc<dyn gateway_admin::UsageDataService>,
    ) -> Result<(), AdminError> {
        self.callbacks.usage.bind(service)
    }

    pub fn bind_account_ports(
        &self,
        access: &Arc<dyn PluginAccountAccess>,
    ) -> Result<(), AdminError> {
        self.callbacks.accounts.bind(access)
    }

    /// 代理读取由 Admin 提供并保活，Runtime 不依赖账号绑定
    pub fn bind_proxy_ports(
        &self,
        access: &Arc<dyn gateway_admin::ports::proxy::PluginProxyAccess>,
    ) -> Result<(), AdminError> {
        self.callbacks.proxies.bind(access)
    }

    /// Key 目录与预算端口由 Admin 组合并保活，完整字段由对应公开合同返回
    pub fn bind_client_key_ports(
        &self,
        access: &Arc<dyn PluginClientKeyAccess>,
    ) -> Result<(), AdminError> {
        self.callbacks.keys.bind(access)
    }

    /// 身份查询独立装配，复用 Core 的认证与冻结权限，不要求绑定模型执行端口
    pub fn bind_client_identity_port(
        &self,
        clients: &Arc<dyn ClientIdentityPort>,
    ) -> Result<(), AdminError> {
        self.callbacks.clients.bind(clients)
    }

    /// Core 激活后一次性绑定嵌套执行与亲和查询端口；Runtime 仅保存 Weak，避免组合根强环
    pub fn bind_model_ports(
        &self,
        models: &Arc<dyn NestedModelExecutionPort>,
        affinity: &Arc<dyn AffinityLookupPort>,
    ) -> Result<(), AdminError> {
        self.callbacks.models.bind(models)?;
        self.callbacks.affinity.bind(affinity)
    }

    pub fn bind_resource_ports(
        &self,
        access: &Arc<dyn gateway_admin::ports::plugin_resources::PluginResourceAccess>,
    ) -> Result<(), AdminError> {
        self.callbacks.resources.bind(access)
    }

    /// 调用方必须先停止接收 HTTP 与 Worker；这里拒绝新候选并等待全部插件 I/O 退出
    pub async fn shutdown(&self) {
        self.generations.shutdown().await;
    }

    #[must_use]
    pub fn observer_registry(&self) -> RequestObserverExtensionIndex {
        self.extensions.observers.clone()
    }

    #[must_use]
    pub fn policy_registry(&self) -> RequestPolicyExtensionIndex {
        self.extensions.policies.clone()
    }

    /// 执行计划按同一发布身份解析，索引不延长代次寿命
    #[must_use]
    pub fn execution_registry(&self) -> ExecutionExtensionIndex {
        self.extensions.execution.clone()
    }

    #[must_use]
    pub fn frontend_authentication_registry(&self) -> FrontendAuthenticationExtensionIndex {
        self.extensions.authentications.clone()
    }
}
