//! 校验并准备插件上游适配声明与能力绑定

use std::sync::Arc;

use gateway_admin::model::{AdminError, plugins::instances::PluginInstance, problem::RuntimeError};
use gateway_plugin_sdk::{
    Capability, Manifest,
    call::upstream_adapter::{REGISTER_METHOD, UpstreamAdapterRegistration},
};

use super::{AdapterEntry, PluginUpstreamAdapter};
use crate::{
    RpcSession, adapter::scope::BindingScope, callback::PluginCallbacks,
    upstream_target::UpstreamTarget,
};

const MAXIMUM_ADAPTERS: usize = 16;

pub(crate) async fn prepare(
    manifest: &Manifest,
    instance_id: &str,
    scope: Option<BindingScope>,
    session: Arc<RpcSession>,
    callbacks: Arc<PluginCallbacks>,
) -> Result<Vec<AdapterEntry>, AdminError> {
    let Some(contribution) = manifest.contributes.get(&Capability::UpstreamAdapter) else {
        return Ok(Vec::new());
    };
    let registration: UpstreamAdapterRegistration =
        crate::adapter::read_registration(&session, REGISTER_METHOD, Capability::UpstreamAdapter)
            .await?;
    if registration.adapters.len() > MAXIMUM_ADAPTERS {
        return Err(RuntimeError::AdapterLimit {
            limit: MAXIMUM_ADAPTERS,
        }
        .into());
    }
    let mut entries = Vec::new();
    for declaration in registration.adapters {
        let target = Arc::new(UpstreamTarget::compile(&declaration)?);
        if let Some(scope) = &scope {
            entries.push(AdapterEntry {
                instance_id: instance_id.to_owned(),
                scope: scope.clone(),
                adapter: Some(Arc::new(PluginUpstreamAdapter {
                    instance_id: instance_id.to_owned(),
                    contribution_id: contribution.id.clone(),
                    declaration,
                    target,
                    session: Arc::clone(&session),
                    callbacks: Arc::clone(&callbacks),
                    connections: Arc::default(),
                })),
            });
        }
    }
    Ok(entries)
}

pub(crate) fn unavailable_entries(
    instance: &PluginInstance,
) -> Result<Vec<AdapterEntry>, AdminError> {
    instance
        .bindings
        .iter()
        .filter(|binding| binding.stage == "upstream")
        .map(|binding| {
            Ok(AdapterEntry {
                instance_id: instance.id.clone(),
                scope: BindingScope::compile(binding)?,
                adapter: None,
            })
        })
        .collect()
}
