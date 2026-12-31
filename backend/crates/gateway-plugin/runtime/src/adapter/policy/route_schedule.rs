//! 插件模型路由与账号调度调用，以及请求事实的线协议投影

use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use bytes::Bytes;
use futures::future::BoxFuture;
use gateway_core::{
    account::ProviderAccountId,
    engine::policy::{
        AccountScheduleDecision, AccountScheduleInput, AccountScheduleRole, ModelRouteDecision,
        ModelRouteInput, RequestPolicyFault, RequestPolicyPlan, RequestPolicyScope,
        RequestPolicyStage,
    },
    identity::ProviderKind,
    operation::{Operation, ProviderHttpHeader},
    routing::PublicModelId,
};
use gateway_plugin_sdk::{
    Stage,
    call::policy::{
        AccountScheduleCandidate as WireAccountScheduleCandidate,
        AccountScheduleDecision as WireAccountScheduleDecision,
        AccountScheduleRequest as WireAccountScheduleRequest,
        AccountScheduleRole as WireAccountScheduleRole,
        ModelRouteDecision as WireModelRouteDecision, ModelRouteRequest, PolicyHeader,
    },
};

use super::{AccountSchedulerEntry, ModelRouterEntry, PluginRequestPolicyPlan};
use crate::model_headers::{HeaderBudget, MAX_HEADER_VALUE_BYTES};

const OPAQUE_HEADERS_KEY: &str = "opaque_request_headers";

impl RequestPolicyPlan for PluginRequestPolicyPlan {
    fn matches(&self, stage: RequestPolicyStage, scope: RequestPolicyScope<'_>) -> bool {
        // 不可用的绑定也要执行其故障策略，不能因没有会话而跳过
        match stage {
            RequestPolicyStage::Routing => self
                .routers
                .iter()
                .any(|entry| entry.scope.matches_policy(&entry.instance_id, scope)),
            RequestPolicyStage::Scheduling => self
                .schedulers
                .iter()
                .any(|entry| entry.scope.matches_policy(&entry.instance_id, scope)),
            RequestPolicyStage::Retry => self
                .retries
                .iter()
                .any(|entry| entry.scope.matches_policy(&entry.instance_id, scope)),
        }
    }

    fn retry_decision(
        &self,
        input: gateway_core::engine::policy::RetryInput,
    ) -> BoxFuture<'static, Result<gateway_core::engine::policy::RetryDecision, RequestPolicyFault>>
    {
        super::retry::decide(self.retries.clone(), input)
    }

    fn route_model(
        &self,
        input: ModelRouteInput,
    ) -> BoxFuture<'static, Result<ModelRouteDecision, RequestPolicyFault>> {
        let routers = Arc::clone(&self.routers);
        Box::pin(async move {
            let scope = input.scope();
            let mut projection = None;
            for (index, entry) in routers.iter().enumerate() {
                if !entry.scope.matches_policy(&entry.instance_id, scope) {
                    continue;
                }
                let result =
                    route_with_entry(entry, &input, &mut projection, index + 1 == routers.len())
                        .await;
                match result {
                    Ok(ModelRouteDecision::Unhandled) => continue,
                    Ok(decision) => return Ok(decision),
                    Err(())
                        if entry.failure_policy
                            == gateway_admin::model::plugins::instances::PluginFailurePolicy::Delegate =>
                    {
                        tracing::warn!(
                            plugin_id = entry.plugin_id,
                            instance_id = entry.instance_id,
                            request_id = input.request_id().as_str(),
                            "插件模型路由失败，按绑定委托后续策略"
                        );
                    }
                    Err(()) => return Err(RequestPolicyFault),
                }
            }
            Ok(ModelRouteDecision::Unhandled)
        })
    }

    fn schedule_account(
        &self,
        input: AccountScheduleInput,
    ) -> BoxFuture<'static, Result<AccountScheduleDecision, RequestPolicyFault>> {
        let schedulers = Arc::clone(&self.schedulers);
        Box::pin(async move {
            let scope = input.scope();
            let Some(entry) = schedulers
                .iter()
                .find(|entry| entry.scope.matches_policy(&entry.instance_id, scope))
            else {
                return Ok(AccountScheduleDecision::Delegate);
            };
            match schedule_with_entry(entry, &input).await {
                Ok(decision) => Ok(decision),
                Err(())
                    if entry.failure_policy
                        == gateway_admin::model::plugins::instances::PluginFailurePolicy::Delegate =>
                {
                    tracing::warn!(
                        plugin_id = entry.plugin_id,
                        instance_id = entry.instance_id,
                        request_id = input.request_id().as_str(),
                        "插件账号调度失败，按绑定委托内置策略"
                    );
                    Ok(AccountScheduleDecision::Delegate)
                }
                Err(()) => Err(RequestPolicyFault),
            }
        })
    }
}

#[derive(Clone)]
struct RouteProjection {
    params: serde_json::Value,
    payload: Bytes,
    request: Option<Arc<gateway_plugin_sdk::RequestContext>>,
}

fn project_route(input: &ModelRouteInput) -> Result<RouteProjection, ()> {
    let projection = operation_projection(input.operation())?;
    let headers = project_request_headers(input.operation(), projection.context)?;
    let request = ModelRouteRequest {
        request_id: input.request_id().as_str().to_owned(),
        operation: input.operation().kind().as_str().to_owned(),
        protocol: projection.protocol.to_owned(),
        model: input.requested_model().as_str().to_owned(),
        available_providers: input
            .available_providers()
            .iter()
            .map(|provider| provider.as_str().to_owned())
            .collect(),
        headers,
    };
    Ok(RouteProjection {
        params: serde_json::to_value(request).map_err(|_| ())?,
        payload: projection.body.to_bytes()?,
        request: crate::adapter::request_context(input.scope().extensions.request()),
    })
}

async fn route_with_entry(
    entry: &ModelRouterEntry,
    input: &ModelRouteInput,
    projection: &mut Option<Result<RouteProjection, ()>>,
    last: bool,
) -> Result<ModelRouteDecision, ()> {
    let invocation = entry.invocation.as_ref().ok_or(())?;
    // 首个可用实例才投影，委托链共享正文与入口快照，末个绑定直接取走参数
    let projected = if last {
        projection.take().unwrap_or_else(|| project_route(input))
    } else {
        projection
            .get_or_insert_with(|| project_route(input))
            .clone()
    }?;
    let mut context = invocation
        .session
        .context(Stage::Routing, invocation.session.budget(Stage::Routing));
    context.request = projected.request;
    context.request_id = Some(input.request_id().as_str().to_owned());
    let _network_scope = invocation
        .callbacks
        .prepare_data_plane(
            &context,
            Some(input.execution_effects()),
            input.scope().extensions.clone(),
            None,
            gateway_core::lifecycle::CancellationToken::new(),
            input.request_body_limit(),
        )
        .map_err(|_| ())?;
    let reply = invocation
        .session
        .call(
            "policy.route_model",
            context,
            projected.params,
            projected.payload,
        )
        .await
        .map_err(|_| ())?;
    let decision: WireModelRouteDecision = invocation
        .session
        .decode_response(Stage::Routing, reply.result)
        .map_err(|_| ())?;
    match decision {
        WireModelRouteDecision::Unhandled => Ok(ModelRouteDecision::Unhandled),
        WireModelRouteDecision::Reject => Ok(ModelRouteDecision::Reject),
        WireModelRouteDecision::Route { provider, model } => {
            let provider = provider
                .map(|provider| ProviderKind::new(provider).map_err(|_| ()))
                .transpose()?;
            let model = model
                .map(|model| PublicModelId::new(model).map_err(|_| ()))
                .transpose()?;
            Ok(ModelRouteDecision::Route { provider, model })
        }
    }
}

async fn schedule_with_entry(
    entry: &AccountSchedulerEntry,
    input: &AccountScheduleInput,
) -> Result<AccountScheduleDecision, ()> {
    let invocation = entry.invocation.as_ref().ok_or(())?;
    let candidates = input.candidates();
    let request = WireAccountScheduleRequest {
        request_id: input.request_id().as_str().to_owned(),
        attempt_index: input.attempt_index().get(),
        provider: input.provider().as_str().to_owned(),
        model: input.model().map(str::to_owned),
        candidates: candidates
            .iter()
            .map(|candidate| WireAccountScheduleCandidate {
                account_id: candidate.account_id().as_str().to_owned(),
                session_bound: candidate.session_bound(),
                role: match candidate.role() {
                    AccountScheduleRole::Ordinary => WireAccountScheduleRole::Ordinary,
                    AccountScheduleRole::Preferred => WireAccountScheduleRole::Preferred,
                    AccountScheduleRole::FollowOnly => WireAccountScheduleRole::FollowOnly,
                    AccountScheduleRole::Pinned => WireAccountScheduleRole::Pinned,
                },
                available: candidate.available(),
                weight: candidate.weight(),
                in_flight: candidate.in_flight(),
                maximum_concurrency: candidate.maximum_concurrency(),
                last_started_at_ms: system_time_millis(candidate.last_started_at()),
                quota_reset_at_ms: system_time_millis(candidate.quota_reset_at()),
                quota_remaining_rank: candidate.quota_remaining_rank(),
                failure_rate_basis_points: candidate.failure_rate_basis_points(),
                first_output_latency_ms: candidate.first_output_latency_ms(),
            })
            .collect(),
    };
    let mut context = invocation.session.context(
        Stage::Scheduling,
        invocation.session.budget(Stage::Scheduling),
    );
    let extensions = input.scope().extensions;
    context.request = crate::adapter::request_context(extensions.request());
    context.request_id = Some(input.request_id().as_str().to_owned());
    context.attempt_id = Some(format!(
        "{}:{}",
        input.request_id().as_str(),
        input.attempt_index()
    ));
    let _network_scope = invocation
        .callbacks
        .prepare_data_plane(
            &context,
            Some(input.execution_effects()),
            extensions.clone(),
            None,
            gateway_core::lifecycle::CancellationToken::new(),
            input.request_body_limit(),
        )
        .map_err(|_| ())?;
    let reply = invocation
        .session
        .call(
            "policy.schedule_account",
            context,
            serde_json::to_value(request).map_err(|_| ())?,
            Vec::new(),
        )
        .await
        .map_err(|_| ())?;
    let decision: WireAccountScheduleDecision = invocation
        .session
        .decode_response(Stage::Scheduling, reply.result)
        .map_err(|_| ())?;
    match decision {
        WireAccountScheduleDecision::Delegate => Ok(AccountScheduleDecision::Delegate),
        WireAccountScheduleDecision::Reject => Ok(AccountScheduleDecision::Reject),
        WireAccountScheduleDecision::DelegateFiltered {
            exclude_account_ids,
        } => {
            let excluded = exclude_account_ids
                .into_iter()
                .map(ProviderAccountId::new)
                .collect::<Result<_, _>>()
                .map_err(|_| ())?;
            Ok(AccountScheduleDecision::DelegateFiltered(excluded))
        }
        WireAccountScheduleDecision::DelegateDelayed {
            delay_ms_by_account,
        } => {
            let delays = delay_ms_by_account
                .into_iter()
                .map(|(id, delay)| ProviderAccountId::new(id).map(|id| (id, delay)))
                .collect::<Result<_, _>>()
                .map_err(|_| ())?;
            Ok(AccountScheduleDecision::DelegateDelayed(delays))
        }
        WireAccountScheduleDecision::Pick { account_id } => {
            let account_id = ProviderAccountId::new(account_id).map_err(|_| ())?;
            Ok(AccountScheduleDecision::Pick(account_id))
        }
    }
}

struct OperationProjection<'a> {
    protocol: &'a str,
    body: OperationBody<'a>,
    context: &'a serde_json::Map<String, serde_json::Value>,
}

enum OperationBody<'a> {
    Object(&'a serde_json::Map<String, serde_json::Value>),
    Raw(&'a Bytes),
}

impl OperationBody<'_> {
    fn to_bytes(&self) -> Result<Bytes, ()> {
        match self {
            Self::Raw(body) => Ok(Bytes::clone(body)),
            Self::Object(body) => serde_json::to_vec(body).map(Bytes::from).map_err(|_| ()),
        }
    }
}

fn operation_projection(operation: &Operation) -> Result<OperationProjection<'_>, ()> {
    Ok(match operation {
        Operation::Generate(request) => {
            let payload = request.protocol_payload();
            OperationProjection {
                protocol: payload.protocol(),
                body: OperationBody::Object(payload.body()),
                context: payload.context(),
            }
        }
        Operation::GenerateImage(request) => {
            let payload = request.payload();
            OperationProjection {
                protocol: payload.protocol(),
                body: OperationBody::Raw(payload.body()),
                context: payload.context(),
            }
        }
        Operation::Search(request) => {
            let payload = request.payload();
            OperationProjection {
                protocol: payload.protocol(),
                body: OperationBody::Raw(payload.body()),
                context: payload.context(),
            }
        }
        Operation::CountTokens(request) => {
            let payload = request.payload();
            OperationProjection {
                protocol: payload.protocol(),
                body: OperationBody::Raw(payload.body()),
                context: payload.context(),
            }
        }
        Operation::ProviderHttp(request) => {
            let payload = request.payload();
            OperationProjection {
                protocol: payload.protocol(),
                body: OperationBody::Raw(payload.body()),
                context: payload.context(),
            }
        }
        _ => return Err(()),
    })
}

fn project_request_headers(
    operation: &Operation,
    context: &serde_json::Map<String, serde_json::Value>,
) -> Result<Vec<PolicyHeader>, ()> {
    match operation {
        Operation::ProviderHttp(request) => project_provider_http_headers(request.headers()),
        _ => project_headers(context),
    }
}

fn project_provider_http_headers(headers: &[ProviderHttpHeader]) -> Result<Vec<PolicyHeader>, ()> {
    let mut budget = HeaderBudget::new(headers.len())?;
    let mut projected = Vec::with_capacity(headers.len());
    for header in headers {
        budget.consume(header.name(), header.value().len())?;
        projected.push(PolicyHeader {
            name: header.name().to_ascii_lowercase(),
            value_base64: BASE64.encode(header.value()),
        });
    }
    Ok(projected)
}

fn project_headers(
    context: &serde_json::Map<String, serde_json::Value>,
) -> Result<Vec<PolicyHeader>, ()> {
    let Some(value) = context.get(OPAQUE_HEADERS_KEY) else {
        return Ok(Vec::new());
    };
    let entries = value.as_array().ok_or(())?;
    let mut budget = HeaderBudget::new(entries.len())?;
    let mut projected = Vec::with_capacity(entries.len());
    let mut decoded = [0; MAX_HEADER_VALUE_BYTES];
    for entry in entries {
        let pair = entry.as_array().filter(|pair| pair.len() == 2).ok_or(())?;
        let name = pair[0].as_str().ok_or(())?;
        let value_base64 = pair[1].as_str().ok_or(())?;
        // 非标准值仍按原文透传并计量。解码超出缓冲区时，编码长度也必然超限。
        let value_bytes = BASE64
            .decode_slice(value_base64, &mut decoded)
            .unwrap_or(value_base64.len());
        budget.consume(name, value_bytes)?;
        projected.push(PolicyHeader {
            name: name.to_ascii_lowercase(),
            value_base64: value_base64.to_owned(),
        });
    }
    Ok(projected)
}

fn system_time_millis(value: Option<SystemTime>) -> Option<u64> {
    value?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_millis()
        .try_into()
        .ok()
}
