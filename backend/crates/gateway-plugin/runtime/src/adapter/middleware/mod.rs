//! 编译各挂载边界的中间件绑定，组合为独立执行计划

mod execution;
mod http;
mod outbound;
mod request;
mod service;
mod websocket;

use crate::{
    RpcSession,
    adapter::scope::{BindingScope, BoundStage},
    callback::PluginCallbacks,
};
use gateway_admin::model::{
    AdminError,
    plugins::{PluginContribution, instances::PluginInstance},
    problem::{PluginError, RuntimeError},
};
use gateway_core::{account::AccountRelation, engine::middleware::MiddlewareMount};
use gateway_plugin_sdk::call::middleware::AccountRelation as WireAccountRelation;
use gateway_plugin_sdk::{Capability, Manifest, Stage};
use serde::{
    Deserialize,
    de::value::{Error as DecodeError, StrDeserializer},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    sync::Arc,
};
use wildmatch::WildMatch;

#[derive(Clone)]
struct MiddlewareInvocationPorts {
    session: Arc<RpcSession>,
    callbacks: Arc<PluginCallbacks>,
    omit_body: bool,
}

fn wire_account_relation(relation: AccountRelation) -> WireAccountRelation {
    match relation {
        AccountRelation::Same => WireAccountRelation::Same,
        AccountRelation::Different => WireAccountRelation::Different,
        AccountRelation::Unknown => WireAccountRelation::Unknown,
    }
}

#[derive(Clone)]
pub(crate) struct MiddlewareEntry {
    order: i32,
    plugin_id: String,
    instance_id: String,
    mount: MiddlewareMount,
    invocation: Option<MiddlewareInvocationPorts>,
    scope: BindingScope,
    http_paths: Box<[WildMatch]>,
    websocket_error_codes: BTreeSet<String>,
}

pub(crate) fn compile_entries(
    manifest: &Manifest,
    instance_id: &str,
    bindings: Vec<BoundStage>,
    session: Arc<RpcSession>,
    callbacks: Arc<PluginCallbacks>,
) -> Result<Vec<MiddlewareEntry>, AdminError> {
    if bindings.is_empty() {
        return Ok(Vec::new());
    }
    let plugin_id = manifest.plugin_id().map_err(|_| PluginError::InvalidId)?;
    let declaration = manifest
        .contributes
        .get(&Capability::Middleware)
        .ok_or(RuntimeError::MiddlewareMissing)?;
    bindings
        .into_iter()
        .map(|binding| {
            let mount =
                middleware_mount(binding.stage).ok_or(RuntimeError::InvalidMiddlewareStage)?;
            let invocation = MiddlewareInvocationPorts {
                session: Arc::clone(&session),
                callbacks: Arc::clone(&callbacks),
                omit_body: declaration.omit_body_at.contains(&binding.stage),
            };
            Ok(compile_entry(
                &plugin_id,
                instance_id,
                mount,
                binding,
                Some(invocation),
                &declaration.http_paths,
                &declaration.websocket_error_codes,
            ))
        })
        .collect()
}

/// 进程不可用时保留挂载与范围，只有匹配的调用会收到故障
pub(crate) fn unavailable_entries(
    instance: &PluginInstance,
    middleware: Option<&PluginContribution>,
) -> Result<Vec<MiddlewareEntry>, AdminError> {
    let empty = BTreeSet::new();
    instance
        .bindings
        .iter()
        .filter_map(|binding| {
            let stage =
                Stage::deserialize(StrDeserializer::<DecodeError>::new(&binding.stage)).ok()?;
            Some((binding, stage, middleware_mount(stage)?))
        })
        .map(|(binding, stage, mount)| {
            Ok(compile_entry(
                binding
                    .contribution
                    .rsplit_once('.')
                    .map_or(binding.contribution.as_str(), |(plugin, _)| plugin),
                &instance.id,
                mount,
                BoundStage {
                    stage,
                    order: binding.order,
                    scope: BindingScope::compile(binding)?,
                },
                None,
                middleware.map_or(&empty, |declaration| &declaration.http_paths),
                middleware.map_or(&empty, |declaration| &declaration.websocket_error_codes),
            ))
        })
        .collect()
}

fn middleware_mount(stage: Stage) -> Option<MiddlewareMount> {
    match stage {
        Stage::Http => Some(MiddlewareMount::Http),
        Stage::Service => Some(MiddlewareMount::Service),
        Stage::WebSocket => Some(MiddlewareMount::WebSocket),
        Stage::Request => Some(MiddlewareMount::Request),
        Stage::Attempt => Some(MiddlewareMount::Attempt),
        Stage::Outbound => Some(MiddlewareMount::Outbound),
        _ => None,
    }
}

fn compile_entry(
    plugin_id: &str,
    instance_id: &str,
    mount: MiddlewareMount,
    binding: BoundStage,
    invocation: Option<MiddlewareInvocationPorts>,
    http_paths: &BTreeSet<String>,
    websocket_error_codes: &BTreeSet<String>,
) -> MiddlewareEntry {
    MiddlewareEntry {
        order: binding.order,
        plugin_id: plugin_id.to_owned(),
        instance_id: instance_id.to_owned(),
        mount,
        http_paths: if mount == MiddlewareMount::Http {
            http_paths.iter().map(|path| WildMatch::new(path)).collect()
        } else {
            Box::default()
        },
        websocket_error_codes: if mount == MiddlewareMount::WebSocket {
            websocket_error_codes.clone()
        } else {
            BTreeSet::new()
        },
        invocation,
        scope: binding.scope,
    }
}

pub(crate) struct PluginMiddlewarePlan {
    middleware: BTreeMap<MiddlewareMount, Box<[Arc<MiddlewareEntry>]>>,
}

impl fmt::Debug for PluginMiddlewarePlan {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PluginMiddlewarePlan")
            .field("mounts", &self.middleware.keys())
            .finish_non_exhaustive()
    }
}

impl PluginMiddlewarePlan {
    pub(crate) fn compile(mut entries: Vec<MiddlewareEntry>) -> Option<Arc<Self>> {
        if entries.is_empty() {
            return None;
        }
        entries.sort_by(|left, right| {
            (left.order, &left.plugin_id, &left.instance_id).cmp(&(
                right.order,
                &right.plugin_id,
                &right.instance_id,
            ))
        });
        // 发布时固定各挂载位置的有序候选，消息处理不再扫描其他边界的绑定
        let mut by_mount = BTreeMap::<_, Vec<_>>::new();
        for entry in entries {
            by_mount
                .entry(entry.mount)
                .or_default()
                .push(Arc::new(entry));
        }
        Some(Arc::new(Self {
            middleware: by_mount
                .into_iter()
                .map(|(mount, entries)| (mount, entries.into_boxed_slice()))
                .collect(),
        }))
    }
}
