//! 按发布代次编译有序策略链与互斥的调度范围，统一管理策略调用资源

mod retry;
mod route_schedule;
mod trace;

use std::{fmt, sync::Arc};

use bytes::Bytes;
use gateway_admin::model::{AdminError, plugins::instances::PluginInstance, problem::RuntimeError};
use gateway_core::{
    engine::{extensions::ExtensionCallScope, nested::ExecutionEffects},
    lifecycle::CancellationToken,
};
use gateway_plugin_sdk::{CallContext, Stage, client::Method};
use serde::de::DeserializeOwned;

use crate::{
    RpcSession,
    adapter::scope::{BindingScope, BoundStage},
    callback::PluginCallbacks,
};

#[derive(Clone)]
pub(crate) struct PolicyEntry {
    stage: Stage,
    order: i32,
    plugin_id: String,
    instance_id: String,
    scope: BindingScope,
    invocation: Option<PolicyInvocation>,
}

#[derive(Clone)]
struct PolicyInvocation {
    session: Arc<RpcSession>,
    callbacks: Arc<PluginCallbacks>,
}

struct DecisionCall<'a> {
    context: CallContext,
    extensions: &'a ExtensionCallScope,
    effects: Arc<ExecutionEffects>,
    request_body_limit: Option<usize>,
    params: serde_json::Value,
    payload: Bytes,
}

impl PolicyInvocation {
    async fn decide<P, R: DeserializeOwned, T: trace::DecisionSummary>(
        &self,
        method: Method<P, R>,
        call: DecisionCall<'_>,
        convert: fn(R) -> Result<T, ()>,
    ) -> Result<T, ()> {
        let stage = call.context.stage;
        let _scope = self
            .callbacks
            .prepare_data_plane(
                &call.context,
                Some(call.effects),
                call.extensions.clone(),
                None,
                CancellationToken::new(),
                call.request_body_limit,
            )
            .map_err(|_| ())?;
        let (reply, span) = self
            .session
            .call_with_trace(method.name(), call.context, call.params, call.payload)
            .await
            .map_err(|_| ())?;
        // 三种策略都只返回元数据，不能接受部分有效的混合结果
        let decision = if reply.payload.is_empty() {
            self.session
                .decode_response(stage, reply.result)
                .map_err(|_| ())
                .and_then(convert)
        } else {
            Err(())
        };
        if let Some(span) = span {
            let data = match &decision {
                Ok(decision) => decision.summary(),
                Err(()) => trace::Decision::Invalid,
            };
            span.decision(&data);
        }
        decision
    }
}

pub(crate) fn compile_entries(
    plugin_id: &str,
    instance_id: &str,
    bindings: Vec<BoundStage>,
    session: Arc<RpcSession>,
    callbacks: Arc<PluginCallbacks>,
) -> Vec<PolicyEntry> {
    let invocation = PolicyInvocation { session, callbacks };
    bindings
        .into_iter()
        .map(|binding| PolicyEntry {
            stage: binding.stage,
            order: binding.order,
            plugin_id: plugin_id.to_owned(),
            instance_id: instance_id.to_owned(),
            scope: binding.scope,
            invocation: Some(invocation.clone()),
        })
        .collect()
}

/// 恢复失败时可能无法读取清单，仍按已保存的阶段和范围阻止命中请求
pub(crate) fn unavailable_entries(
    instance: &PluginInstance,
) -> Result<Vec<PolicyEntry>, AdminError> {
    instance
        .bindings
        .iter()
        .filter_map(|binding| {
            let stage = match binding.stage.as_str() {
                "routing" => Stage::Routing,
                "scheduling" => Stage::Scheduling,
                "retry" => Stage::Retry,
                _ => return None,
            };
            Some(BindingScope::compile(binding).map(|scope| {
                PolicyEntry {
                    stage,
                    order: binding.order,
                    plugin_id: binding
                        .contribution
                        .rsplit_once('.')
                        .map_or(binding.contribution.as_str(), |(plugin, _)| plugin)
                        .to_owned(),
                    instance_id: instance.id.clone(),
                    scope,
                    invocation: None,
                }
            }))
        })
        .collect()
}

pub(crate) struct PluginRequestPolicyPlan {
    routers: Arc<[PolicyEntry]>,
    schedulers: Arc<[PolicyEntry]>,
    retries: Arc<[PolicyEntry]>,
}

impl fmt::Debug for PluginRequestPolicyPlan {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PluginRequestPolicyPlan")
            .field("router_count", &self.routers.len())
            .field("scheduler_count", &self.schedulers.len())
            .field("retry_count", &self.retries.len())
            .finish_non_exhaustive()
    }
}

impl PluginRequestPolicyPlan {
    pub(crate) fn compile(mut entries: Vec<PolicyEntry>) -> Result<Option<Arc<Self>>, AdminError> {
        if entries.is_empty() {
            return Ok(None);
        }
        entries.sort_by(|left, right| {
            (left.order, &left.plugin_id, &left.instance_id).cmp(&(
                right.order,
                &right.plugin_id,
                &right.instance_id,
            ))
        });
        let mut routers = Vec::new();
        let mut schedulers = Vec::new();
        let mut retries = Vec::new();
        for entry in entries {
            match entry.stage {
                Stage::Routing => routers.push(entry),
                Stage::Scheduling => schedulers.push(entry),
                Stage::Retry => retries.push(entry),
                _ => return Err(RuntimeError::InvalidPolicyStage.into()),
            }
        }
        for (index, left) in schedulers.iter().enumerate() {
            if schedulers[index + 1..]
                .iter()
                .any(|right| left.scope.overlaps(&right.scope))
            {
                return Err(RuntimeError::SchedulingOverlap.into());
            }
        }
        Ok(Some(Arc::new(Self {
            routers: routers.into(),
            schedulers: schedulers.into(),
            retries: retries.into(),
        })))
    }
}
