//! 独立插件平台的注册、账号准入与执行

mod account;
mod execution;
mod pricing;
mod registration;
mod scheduling;
mod serve;
mod stream;

use std::sync::Arc;

use gateway_core::{
    account::ProviderAccountId,
    concurrency::ConcurrencyWaitQueue,
    error::{ProviderError, ProviderErrorKind as Kind},
    identity::ProviderKind,
    provider_ports::{ProviderCooldownPort, ProviderLeasePort, ProviderSessionAffinityPort},
    routing::ContributedModel,
    upstream::UpstreamSendState,
};
use gateway_plugin_sdk::call::provider::ProviderRegistration;

use crate::{
    RpcSession,
    callback::{PluginCallbacks, upstream::ConnectionPool},
    upstream_target::UpstreamTarget,
};

pub(crate) use registration::{RegisteredProvider, prepare};

pub(crate) struct PluginProvider {
    provider: ProviderKind,
    registration: ProviderRegistration,
    instance_id: String,
    contribution_id: String,
    target: Option<Arc<UpstreamTarget>>,
    session: Arc<RpcSession>,
    callbacks: Arc<PluginCallbacks>,
    connections: Arc<ConnectionPool>,
    leases: Arc<dyn ProviderLeasePort>,
    queue: Arc<ConcurrencyWaitQueue<ProviderAccountId>>,
    affinity: Arc<dyn ProviderSessionAffinityPort>,
    outbound: gateway_core::account::AccountOutboundPolicy,
    cooldowns: Arc<dyn ProviderCooldownPort>,
    catalog_revision: u64,
    pub(crate) models: Vec<ContributedModel>,
}

fn reject(kind: Kind) -> ProviderError {
    ProviderError::new(kind, UpstreamSendState::NotSent).with_retry_prohibited()
}
