//! 组装实例宿主端口及调用资源索引，保持资源与插件实例同寿命

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, OnceLock, Weak},
};

use gateway_admin::model::AdminError;
use gateway_host::outbound::{HttpClient, NetworkPolicy};
use tokio::sync::Semaphore;

use super::{
    CallResources, CallbackScope, MiddlewareCallback, PluginAccountPortSlot,
    PluginAffinityPortSlot, PluginClientIdentityPortSlot, PluginClientKeyPortSlot,
    PluginModelPortSlot, PluginProxyPortSlot, PluginResourcePorts,
};
use super::{
    accounts, affinity, client, data, keys, log, model, private_state, request_limits, resources,
    services,
};

/// 运行时共享的宿主端口与预算，实例只派生自己的调用作用域和资源索引
#[derive(Clone)]
pub(crate) struct PluginCallbackPorts {
    log_slots: Arc<Semaphore>,
    pub(crate) request_limits: Arc<request_limits::RequestLimits>,
    pub(crate) usage: Arc<super::usage::UsagePorts>,
    pub(crate) services: Arc<services::ServicePorts>,
    http: Arc<HttpClient>,
    pub(crate) accounts: Arc<PluginAccountPortSlot>,
    pub(crate) proxies: Arc<PluginProxyPortSlot>,
    pub(crate) keys: Arc<PluginClientKeyPortSlot>,
    pub(crate) clients: Arc<PluginClientIdentityPortSlot>,
    pub(crate) models: Arc<PluginModelPortSlot>,
    pub(crate) affinity: Arc<PluginAffinityPortSlot>,
    pub(crate) resources: Arc<PluginResourcePorts>,
}

impl PluginCallbackPorts {
    pub(crate) fn new(http: Arc<HttpClient>, maximum_callbacks: usize) -> Self {
        Self {
            log_slots: Arc::new(Semaphore::new(
                maximum_callbacks.min(Semaphore::MAX_PERMITS),
            )),
            request_limits: Arc::default(),
            usage: Arc::default(),
            services: Arc::default(),
            http,
            accounts: Arc::new(PluginAccountPortSlot::new()),
            proxies: Arc::new(PluginProxyPortSlot::new()),
            keys: Arc::new(PluginClientKeyPortSlot::new()),
            clients: Arc::new(PluginClientIdentityPortSlot::new()),
            models: Arc::new(PluginModelPortSlot::new()),
            affinity: Arc::new(PluginAffinityPortSlot::new()),
            resources: Arc::new(PluginResourcePorts::new()),
        }
    }
}

pub(crate) struct PluginCallbacks {
    pub(super) usage: Arc<super::usage::UsagePorts>,
    pub(super) registration_body_limit: Option<usize>,
    pub(super) services: Arc<services::ServicePorts>,
    pub(super) service_actor: gateway_admin::model::usage_data::UsageActor,
    pub(super) accounts: accounts::PluginAccounts,
    pub(super) proxies: Arc<PluginProxyPortSlot>,
    pub(super) resources: resources::PluginResources,
    pub(super) provider: OnceLock<super::provider::ProviderScope>,
    pub(super) data: data::PluginData,
    pub(super) keys: keys::PluginClientKeys,
    pub(super) affinity: affinity::PluginAffinity,
    pub(super) log: log::PluginLog,
    pub(super) clients: Arc<client::PluginClients>,
    pub(super) models: model::PluginModels,
    pub(super) private_state: Arc<private_state::PluginPrivateState>,
    pub(super) http: Arc<HttpClient>,
    pub(super) network: NetworkPolicy,
    pub(super) scopes: Mutex<BTreeMap<String, Weak<CallbackScope>>>,
    pub(super) pending_middleware: Mutex<BTreeMap<String, Arc<dyn MiddlewareCallback>>>,
    pub(super) calls: Mutex<BTreeMap<u64, Arc<CallResources>>>,
    pub(super) maximum_buffered_body_bytes: usize,
    pub(super) request_limits: Arc<request_limits::RequestLimits>,
}

impl PluginCallbacks {
    pub(super) fn scope_trace(
        &self,
        context: &gateway_plugin_sdk::CallContext,
    ) -> gateway_core::diagnostics::TraceContext {
        let trace = self
            .scopes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&context.resource_scope_id)
            .and_then(Weak::upgrade)
            .map(|scope| scope.extension_scope.trace().clone())
            .unwrap_or_default();
        // 入口 HTTP 或独立服务调用可以早于模型请求，只有确实发起调用才按入口 ID 输出日志
        if !trace.is_enabled()
            && tracing::enabled!(target: "request_trace", tracing::Level::INFO)
            && let Some(id) = context.request_id.as_deref()
        {
            return gateway_core::diagnostics::TraceContext::new(id);
        }
        trace
    }

    pub(crate) fn new(
        instance: &gateway_admin::model::plugins::instances::PluginInstance,
        maximum_buffered_body_bytes: usize,
        manifest: &gateway_plugin_sdk::Manifest,
        registration_body_limit: Option<usize>,
        private_state: Arc<private_state::PluginPrivateState>,
        ports: PluginCallbackPorts,
    ) -> Result<Self, AdminError> {
        let clients = Arc::new(client::PluginClients::new(ports.clients));
        Ok(Self {
            usage: ports.usage,
            registration_body_limit,
            services: ports.services,
            service_actor: gateway_admin::model::usage_data::UsageActor::Plugin {
                publisher: manifest.publisher.clone(),
                name: manifest.name.clone(),
                instance_id: instance.id.clone(),
                provider_id: if manifest
                    .contributes
                    .contains_key(&gateway_plugin_sdk::Capability::Provider)
                {
                    let id = instance
                        .configuration
                        .get("provider_id")
                        .and_then(serde_json::Value::as_str)
                        .ok_or_else(|| {
                            AdminError::invalid("Provider 平台标识无效或与实例配置不符")
                        })?;
                    Some(id.to_owned())
                } else {
                    None
                },
            },
            resources: resources::PluginResources::new(instance, ports.resources),
            provider: OnceLock::new(),
            data: data::PluginData::new(ports.accounts.clone(), ports.keys.clone()),
            accounts: accounts::PluginAccounts::new(ports.accounts),
            proxies: ports.proxies,
            keys: keys::PluginClientKeys::new(instance, ports.keys),
            affinity: affinity::PluginAffinity::new(ports.affinity),
            log: log::PluginLog::new(manifest, ports.log_slots)
                .map_err(|_| AdminError::invalid("插件清单身份不合法"))?,
            clients: clients.clone(),
            models: model::PluginModels::new(
                ports.models,
                clients,
                ports.request_limits.clone(),
                maximum_buffered_body_bytes,
            ),
            private_state,
            http: ports.http,
            network: NetworkPolicy::unrestricted(),
            scopes: Mutex::new(BTreeMap::new()),
            pending_middleware: Mutex::new(BTreeMap::new()),
            calls: Mutex::new(BTreeMap::new()),
            maximum_buffered_body_bytes,
            request_limits: ports.request_limits,
        })
    }
}
