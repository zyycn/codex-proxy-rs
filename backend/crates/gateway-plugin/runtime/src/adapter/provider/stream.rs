//! 按需启动独立平台端点，逐个交付协议事件，在 RPC 终态确认后绑定任务

use std::sync::Arc;

use futures::{TryStreamExt, future::BoxFuture, stream};
use gateway_admin::model::plugin_provider::{EndpointAccountBinding, ProviderExecutionCheck};
use gateway_core::{
    engine::{AttemptContext, provider::EventStream, upstream_adapter::UpstreamAccountConnection},
    error::{ProviderError, ProviderErrorKind},
    event::{
        FinishReason, GatewayEvent, ProtocolWireEvent, ProviderEvent, ProviderResponseHeader,
        ProviderResponseMetadata, ProviderResponseObservation, ResponseMeta,
    },
    metering::Usage,
    operation::RawHttpPayload,
    upstream::UpstreamSendState,
};
use gateway_plugin_sdk::{
    Stage,
    call::{
        provider::{
            BoundResponse, EndpointBinding, EndpointChunk, EndpointEvent, EndpointRequest,
            SERVE_METHOD,
        },
        upstream_adapter::UpstreamTransport,
    },
};

use super::{PluginProvider, pricing::Pricing, reject};
use crate::{
    RpcStream,
    adapter::upstream_adapter::{
        authorize_provider_execution, decode_usage,
        failure::{fault_error, invalid, rpc_error},
        send_state,
    },
    callback::{
        CallbackScope, EndpointInvocation, PluginCallbacks, request_limits,
        upstream::{ConnectionOwner, ManagedUpstream},
    },
};

pub(super) struct BoundTask {
    pub(super) task_id: String,
    pub(super) version: i64,
}

pub(super) struct EndpointAuthorization {
    pub(super) check: ProviderExecutionCheck,
    pub(super) bound: Option<BoundTask>,
}

enum TaskAccount {
    Scheduled(String),
    Bound {
        task_id: String,
        binding: EndpointAccountBinding,
    },
}

struct ActiveCall {
    stream: RpcStream,
    _scope: Arc<CallbackScope>,
    managed: Option<Arc<ManagedUpstream>>,
    callbacks: Arc<PluginCallbacks>,
    context: AttemptContext,
    deadline: BoxFuture<'static, ()>,
    task_account: Option<TaskAccount>,
    pricing: Pricing,
    transport: &'static str,
    websocket: bool,
    started: bool,
}

pub(super) fn serve(
    provider: Arc<PluginProvider>,
    context: AttemptContext,
    request: EndpointRequest,
    payload: RawHttpPayload,
    authorization: Option<EndpointAuthorization>,
    pricing: Pricing,
    connection: Option<Arc<dyn UpstreamAccountConnection>>,
) -> EventStream {
    // Core 首次轮询时才允许复核授权、接管上传并把凭据交给子进程
    let start = begin(
        provider,
        context,
        request,
        payload,
        authorization,
        pricing,
        connection,
    );
    let events = stream::once(start)
        .map_ok(|call| {
            stream::try_unfold(Some(call), |state| async move {
                let Some(mut call) = state else {
                    return Ok(None);
                };
                let (event, completed) = call.next().await?;
                Ok(Some((event, (!completed).then_some(call))))
            })
        })
        .try_flatten()
        .map_err(ProviderError::with_retry_prohibited);
    Box::pin(events)
}

async fn begin(
    provider: Arc<PluginProvider>,
    context: AttemptContext,
    request: EndpointRequest,
    payload: RawHttpPayload,
    authorization: Option<EndpointAuthorization>,
    pricing: Pricing,
    connection: Option<Arc<dyn UpstreamAccountConnection>>,
) -> Result<ActiveCall, ProviderError> {
    let bad_request = || invalid(UpstreamSendState::NotSent);
    let local_failure = |error| fault_error(error, UpstreamSendState::NotSent);
    let check = authorization.as_ref().map(|auth| &auth.check);
    match (&request.account, check, &connection) {
        (None, None, None) => {}
        (Some(account), Some(check), Some(connection))
            if account.account_id == check.account_id
                && account.account_id == connection.account_id().as_str()
                && account.credential_revision == check.credential_revision
                && account.credential_revision == connection.credential_revision().get()
                && check.client_key_id == context.client_api_key_ref().as_str()
                && check.provider_id == provider.provider.as_str()
                && check.model_id == request.upstream_model =>
        {
            authorize_provider_execution(&provider.callbacks, &context, check).await?;
        }
        _ => return Err(bad_request()),
    }
    let timeout = context
        .deadline()
        .bounded(provider.session.budget(Stage::Upstream));
    if context.cancellation().is_cancelled() {
        return Err(reject(ProviderErrorKind::Cancelled));
    }
    if timeout.is_zero() {
        return Err(reject(ProviderErrorKind::Timeout));
    }
    let mut rpc = provider.session.context(Stage::Upstream, timeout);
    rpc.resource_stream = true;
    rpc.request = crate::adapter::request_context(context.extension_scope().request());
    rpc.request_id = Some(context.request_id().as_str().to_owned());
    rpc.attempt_id = Some(format!(
        "{}:{}",
        context.request_id().as_str(),
        context.attempt_index()
    ));
    let transport = connection
        .as_ref()
        .and(provider.registration.upstream.as_ref())
        .map(|upstream| upstream.transport);
    let managed = if let Some(account) = &connection {
        rpc.account_id = Some(account.account_id().as_str().to_owned());
        rpc.credential_revision = Some(account.credential_revision().get());
        managed_upstream(
            &provider,
            &context,
            account,
            transport == Some(UpstreamTransport::WebSocket),
        )?
    } else {
        None
    };
    let request_body_limit = context
        .request_body_limit()
        .map(Ok)
        .unwrap_or_else(|| provider.callbacks.request_body_limit())
        .map_err(local_failure)?;
    if payload.body().len() > request_body_limit {
        return Err(local_failure(request_limits::too_large()));
    }
    let websocket = request.websocket;
    let transport = transport.map_or("plugin", UpstreamTransport::as_str);
    context.trace().record(
        "plugin.provider",
        serde_json::json!({
            "instanceId": provider.instance_id, "providerId": request.provider_id,
            "operation": request.operation, "method": request.method, "websocket": websocket,
            "generation": rpc.generation, "transport": transport
        }),
    );
    let bytes = request
        .encode(payload.body().to_vec())
        .map_err(|source| bad_request().with_source(source))?;
    let scope = provider
        .callbacks
        .prepare_endpoint(
            &rpc,
            EndpointInvocation {
                managed: managed.clone(),
                extensions: context
                    .extension_scope()
                    .extending(provider.instance_id.clone())
                    .ok_or_else(bad_request)?,
                request_body_limit,
                account: connection.as_deref(),
                effects: context.execution_effects(),
                upload: payload.upload(),
                websocket,
            },
        )
        .map_err(local_failure)?;
    // RPC 建连预算只约束初始回复，读取与绑定共享本次尝试的剩余期限
    let mut deadline = context.deadline().wait();
    let sent = || send_state(managed.as_deref());
    let stream = tokio::select! {
        biased;
        () = context.cancellation().cancelled() => return Err(ProviderError::new(ProviderErrorKind::Cancelled, sent())),
        () = &mut deadline => return Err(ProviderError::new(ProviderErrorKind::Timeout, sent())),
        result = provider.session.call_stream(SERVE_METHOD, rpc, serde_json::json!({}), bytes) => result.map_err(|error| rpc_error(error, sent()))?,
    };
    if !stream.initial.payload.is_empty() || stream.initial.result != serde_json::json!({}) {
        return Err(invalid(sent()));
    }
    Ok(ActiveCall {
        stream,
        _scope: scope,
        managed,
        callbacks: Arc::clone(&provider.callbacks),
        context,
        deadline,
        task_account: authorization.map(|auth| match auth.bound {
            Some(task) => TaskAccount::Bound {
                task_id: task.task_id,
                binding: EndpointAccountBinding {
                    account_id: auth.check.account_id,
                    version: task.version,
                },
            },
            None => TaskAccount::Scheduled(auth.check.account_id),
        }),
        pricing,
        transport,
        websocket,
        started: false,
    })
}

fn managed_upstream(
    provider: &PluginProvider,
    context: &AttemptContext,
    account: &Arc<dyn UpstreamAccountConnection>,
    websocket_allowed: bool,
) -> Result<Option<Arc<ManagedUpstream>>, ProviderError> {
    let Some(target) = &provider.target else {
        return Ok(None);
    };
    let owner = ConnectionOwner {
        client_key_id: context.client_api_key_ref().as_str().to_owned(),
        account_id: account.account_id().as_str().to_owned(),
        credential_revision: account.credential_revision().get(),
    };
    ManagedUpstream::new(
        Arc::clone(account),
        Arc::clone(target),
        Arc::clone(&provider.connections),
        owner,
        None,
        websocket_allowed,
    )
    .map(Some)
    .map_err(|error| fault_error(error, UpstreamSendState::NotSent))
}

impl ActiveCall {
    async fn read(&mut self) -> Result<Option<Vec<u8>>, ProviderError> {
        let sent = || send_state(self.managed.as_deref());
        tokio::select! {
            biased;
            () = self.context.cancellation().cancelled() => Err(ProviderError::new(ProviderErrorKind::Cancelled, sent())),
            () = &mut self.deadline => Err(ProviderError::new(ProviderErrorKind::Timeout, sent())),
            result = self.stream.next() => result.map_err(|error| rpc_error(error, sent())),
        }
    }

    async fn next(&mut self) -> Result<(ProviderEvent, bool), ProviderError> {
        let chunk = self.read().await?;
        let sent = send_state(self.managed.as_deref());
        let bytes = chunk.ok_or_else(|| invalid(sent))?;
        let response =
            EndpointEvent::decode(&bytes).map_err(|source| invalid(sent).with_source(source))?;
        let completed = matches!(response, EndpointEvent::Complete { .. });
        let first = !self.started;
        let meta = || ResponseMeta::for_provider_endpoint(self.context.request_id().as_str());
        let event = match response {
            EndpointEvent::Head { status, headers } => {
                if !first
                    || (self.websocket && status != 101)
                    || (!self.websocket && !(200..=599).contains(&status))
                {
                    return Err(invalid(sent));
                }
                ProviderEvent::canonical(GatewayEvent::Started(meta()))
                    .with_endpoint_head(status, response_headers(headers))
            }
            EndpointEvent::Chunk(chunk) => {
                let wire = decode_chunk(chunk, self.websocket, sent)?;
                let mut event = ProviderEvent::wire(wire);
                if first {
                    event = event.with_fact(GatewayEvent::Started(meta()));
                }
                event
            }
            EndpointEvent::Complete {
                usage,
                cost_usd,
                binding,
                bound_response,
                provider_data,
            } => {
                let usage = usage.map(|usage| decode_usage(usage, sent)).transpose()?;
                self.complete(
                    usage,
                    cost_usd.as_deref(),
                    sent,
                    binding.as_ref(),
                    provider_data.as_deref(),
                    bound_response,
                )
                .await?
            }
        };
        self.started = true;
        let event = if first && !self.websocket && event.endpoint_head().is_none() {
            event.with_endpoint_head(200, Vec::new())
        } else {
            event
        };
        Ok((event, completed))
    }

    async fn complete(
        &mut self,
        usage: Option<Usage>,
        cost_usd: Option<&str>,
        sent: UpstreamSendState,
        binding: Option<&EndpointBinding>,
        provider_data: Option<&serde_json::Value>,
        bound_response: Option<Box<BoundResponse>>,
    ) -> Result<ProviderEvent, ProviderError> {
        // 与标准模型操作共用观测边界，无法存储的附加数据不影响已取得的计量事实
        let observation = provider_data
            .and_then(|data| serde_json::to_string(data).ok())
            .and_then(ProviderResponseMetadata::new)
            .and_then(|metadata| {
                let transport =
                    gateway_core::upstream::UpstreamTransport::new(self.transport).ok()?;
                Some(ProviderResponseObservation::new(transport).with_provider_metadata(metadata))
            });
        let mut facts = Vec::new();
        let cost = self
            .pricing
            .calculate(cost_usd, usage.as_ref().unwrap_or(&Usage::new()), sent);
        if let Some(usage) = usage {
            facts.push(GatewayEvent::Usage(usage));
        }
        // Core 收到 Completed 后不会再轮询；先确认 RPC 正常结束，避免尾部故障留下任务绑定
        let terminal = async {
            if let Some(cost) = cost? {
                facts.push(GatewayEvent::CalculatedCost(cost));
            }
            // 已经交付的流无法撤回，只有首条 HTTP 事件能选择绑定后交付
            if bound_response.is_some() && (self.started || self.websocket) {
                return Err(invalid(sent));
            }
            self.context.retain_terminal_metering(&facts);
            if self.read().await?.is_some() {
                return Err(invalid(send_state(self.managed.as_deref())));
            }
            if let Some(change) = binding {
                self.apply_binding(change).await?;
            }
            Ok(())
        }
        .await;
        if let Err(error) = terminal {
            // 已取得的计量事实仍需交给 Core 结算，失败时不携带成功事件
            let events = facts
                .into_iter()
                .map(ProviderEvent::canonical)
                .chain(observation.map(ProviderEvent::observation));
            return Err(error.with_atomic_client_events(events.collect()));
        }
        let meta = ResponseMeta::for_provider_endpoint(self.context.request_id().as_str());
        if !self.started {
            facts.insert(0, GatewayEvent::Started(meta.clone()));
        }
        facts.push(GatewayEvent::Completed(
            meta.with_finish_reason(FinishReason::Stop),
        ));
        let mut event = if let Some(response) = bound_response {
            let wire = decode_chunk(EndpointChunk::Data(response.body), false, sent)?;
            ProviderEvent::canonical_with_wire(facts, wire)
                .with_endpoint_head(response.status, response_headers(response.headers))
        } else {
            let mut facts = facts.into_iter();
            let first = facts.next().ok_or_else(|| invalid(sent))?;
            facts.fold(ProviderEvent::canonical(first), ProviderEvent::with_fact)
        };
        if let Some(observation) = observation {
            event.attach_observation(observation);
        }
        Ok(event)
    }

    async fn apply_binding(&mut self, change: &EndpointBinding) -> Result<(), ProviderError> {
        let sent = send_state(self.managed.as_deref());
        let key = self.context.client_api_key_ref().as_str();
        let update = async {
            match (&self.task_account, change) {
                (
                    Some(TaskAccount::Scheduled(account)),
                    EndpointBinding::Bind {
                        task_id,
                        ttl_seconds,
                    },
                ) => {
                    self.callbacks
                        .bind_endpoint_account(key, task_id, account, *ttl_seconds)
                        .await
                }
                (Some(TaskAccount::Bound { task_id, binding }), EndpointBinding::Release) => {
                    self.callbacks
                        .release_endpoint_account(key, task_id, binding)
                        .await
                }
                _ => Err(invalid(sent)),
            }
        };
        tokio::select! {
            biased;
            () = self.context.cancellation().cancelled() => Err(ProviderError::new(ProviderErrorKind::Cancelled, sent)),
            () = &mut self.deadline => Err(ProviderError::new(ProviderErrorKind::Timeout, sent)),
            result = update => result,
        }
    }
}

fn response_headers(headers: Vec<(String, Vec<u8>)>) -> Vec<ProviderResponseHeader> {
    headers
        .into_iter()
        .map(|(name, value)| ProviderResponseHeader::new(name, value.into()))
        .collect()
}

fn decode_chunk(
    chunk: EndpointChunk,
    websocket: bool,
    sent: UpstreamSendState,
) -> Result<ProtocolWireEvent, ProviderError> {
    let bytes = match (websocket, chunk) {
        (false, EndpointChunk::Data(bytes)) => bytes,
        (true, EndpointChunk::Text(text)) => {
            let mut bytes = text.into_bytes();
            bytes.insert(0, 1);
            bytes
        }
        (true, EndpointChunk::Binary(mut bytes)) => {
            bytes.insert(0, 2);
            bytes
        }
        _ => return Err(invalid(sent)),
    };
    ProtocolWireEvent::raw_http_body("provider-http", bytes.into())
        .map_err(|source| invalid(sent).with_source(source))
}
