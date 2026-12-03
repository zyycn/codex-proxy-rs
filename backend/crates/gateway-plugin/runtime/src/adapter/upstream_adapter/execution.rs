//! 执行插件上游适配调用，管理事件流、续接状态与调用生命周期

use std::sync::Arc;

use futures::stream;
use gateway_core::{
    engine::{provider::EventStream, upstream_adapter::UpstreamAdapterInvocation},
    error::{ProviderError, ProviderErrorKind},
    operation::{ExtensionSessionOwner, ProviderSessionState},
    upstream::UpstreamSendState,
};
use gateway_plugin_sdk::{
    CallContext, Stage,
    call::upstream_adapter::{
        ContinuationScope, EXECUTE_METHOD, UpstreamAdapterRequest, UpstreamContinuation,
        UpstreamTransport,
    },
};
use serde::{Deserialize, Serialize};

use super::{
    PluginUpstreamAdapter,
    event::{DecodedEvent, EventDecoder},
    failure::{fault_error, invalid, rpc_error},
};
use crate::{
    RpcStream,
    callback::{
        CallbackScope,
        upstream::{ConnectionOwner, ManagedUpstream},
    },
};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredContinuation {
    continuation: UpstreamContinuation,
    client_key_id: String,
    account_id: String,
    credential_revision: u64,
    connection: Option<String>,
}

struct Execution {
    adapter: Arc<PluginUpstreamAdapter>,
    invocation: UpstreamAdapterInvocation,
    active: Option<ActiveCall>,
    decoder: EventDecoder,
    ended: bool,
}

struct ActiveCall {
    context: CallContext,
    stream: RpcStream,
    managed: Arc<ManagedUpstream>,
    _scope: Arc<CallbackScope>,
}

pub(super) fn execute(
    adapter: Arc<PluginUpstreamAdapter>,
    invocation: UpstreamAdapterInvocation,
) -> EventStream {
    let state = Execution {
        adapter,
        invocation,
        active: None,
        decoder: EventDecoder::default(),
        ended: false,
    };
    // try_unfold 首次 poll 才运行闭包；Core 在此前登记 attempt 并持有账号租约
    Box::pin(stream::try_unfold(state, |mut state| async move {
        if state.ended {
            return Ok(None);
        }
        let result = state.next().await;
        match result {
            Ok(event) => Ok(Some((event, state))),
            Err(error) => {
                let error = state.finish_error(error);
                Err(state.invocation.account.record_failure(error).await)
            }
        }
    }))
}

impl Execution {
    fn finish_error(&mut self, mut error: ProviderError) -> ProviderError {
        if let Some(active) = self.active.take() {
            let managed = Arc::clone(&active.managed);
            // RpcStream 析构同步撤销回调并封存未完成发送，证明不能早于这一步
            drop(active);
            if error.kind() == ProviderErrorKind::RateLimited
                && error.upstream_status() == Some(429)
                && error.send_state() == UpstreamSendState::Sent
                && managed.send_state.get() == UpstreamSendState::Sent
                && managed.replay.rejected_once()
                && !self.decoder.replay_blocked
                && !self.invocation.context.cancellation().is_cancelled()
            {
                error = error.with_replay_safe();
            }
        }
        error
    }

    async fn next(&mut self) -> Result<gateway_core::event::ProviderEvent, ProviderError> {
        if self.active.is_none() {
            self.active = Some(self.begin().await?);
        }
        let active = self
            .active
            .as_mut()
            .ok_or_else(|| invalid(UpstreamSendState::NotSent))?;
        let cancellation = self.invocation.context.cancellation();
        let chunk = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(ProviderError::new(ProviderErrorKind::Cancelled, active.managed.send_state.get())),
            result = active.stream.next() => result.map_err(|error| rpc_error(error, active.managed.send_state.get()))?,
        }.ok_or_else(|| invalid(active.managed.send_state.get()))?;
        let mut decoded = self.decoder.decode(
            &chunk,
            &self.adapter.declaration.protocol,
            self.adapter.declaration.transport.as_str(),
            self.invocation.account.as_ref(),
            active.managed.send_state.get(),
            self.invocation.context.timing_started_at(),
        )?;
        if self.decoder.completed {
            // 先确认 RPC 正常终结，再发布唯一 Completed；否则 Core 不会继续 poll 尾部错误
            let terminal = async {
                let tail = tokio::select! {
                    biased;
                    () = cancellation.cancelled() => return Err(ProviderError::new(ProviderErrorKind::Cancelled, active.managed.send_state.get())),
                    result = active.stream.next() => result.map_err(|error| rpc_error(error, active.managed.send_state.get()))?,
                };
                if tail.is_some() {
                    return Err(invalid(active.managed.send_state.get()));
                }
                self.decoder.finish(active.managed.send_state.get())?;
                attach_continuation(&self.adapter, &self.invocation, active, &mut decoded).await
            }.await;
            if let Err(error) = terminal {
                // 尾部故障不得交付成功 wire，但已经解析的计量事实仍归 Core 结算
                let mut metering: Vec<_> = decoded
                    .event
                    .canonical_facts()
                    .iter()
                    .filter(|fact| {
                        matches!(
                            fact,
                            gateway_core::event::GatewayEvent::Usage(_)
                                | gateway_core::event::GatewayEvent::CalculatedCost(_)
                        )
                    })
                    .cloned()
                    .map(gateway_core::event::ProviderEvent::canonical)
                    .collect();
                if let Some(observation) = decoded.event.response_observation() {
                    metering.push(gateway_core::event::ProviderEvent::observation(
                        observation.clone(),
                    ));
                }
                return Err(error.with_atomic_client_events(metering));
            }
            self.ended = true;
        }
        Ok(decoded.event)
    }

    async fn begin(&self) -> Result<ActiveCall, ProviderError> {
        let invalid = || invalid(UpstreamSendState::NotSent);
        let declaration = &self.adapter.declaration;
        let invocation = &self.invocation;
        if invocation.operation.protocol() != declaration.protocol
            || invocation.metadata.provider().as_str() != declaration.provider.as_str()
            || invocation.metadata.provider_account_id() != invocation.account.account_id()
            || (!declaration.account_ids.is_empty()
                && !declaration
                    .account_ids
                    .iter()
                    .any(|id| id == invocation.account.account_id().as_str()))
            || !declaration
                .authentication_kinds
                .iter()
                .any(|kind| kind == invocation.account.authentication_kind())
        {
            return Err(invalid());
        }
        let timeout = invocation
            .context
            .deadline()
            .bounded(self.adapter.session.budget(Stage::Upstream));
        if timeout.is_zero() || invocation.context.cancellation().is_cancelled() {
            return Err(ProviderError::new(
                ProviderErrorKind::Cancelled,
                UpstreamSendState::NotSent,
            ));
        }
        let mut context = self.adapter.session.context(Stage::Upstream, timeout);
        // 初始回复后由模型执行持有流的期限与取消，RPC 预算只约束建立阶段
        context.resource_stream = true;
        context.request =
            crate::adapter::request_context(invocation.context.extension_scope().request());
        context.request_id = Some(invocation.context.request_id().as_str().to_owned());
        context.attempt_id = Some(format!(
            "{}:{}",
            invocation.context.request_id().as_str(),
            invocation.context.attempt_index()
        ));
        context.account_id = Some(invocation.account.account_id().as_str().to_owned());
        context.credential_revision = Some(invocation.account.credential_revision().get());
        let owner = ConnectionOwner {
            client_key_id: invocation.context.client_api_key_ref().as_str().to_owned(),
            account_id: invocation.account.account_id().as_str().to_owned(),
            credential_revision: invocation.account.credential_revision().get(),
        };
        let previous = previous_continuation(&self.adapter, invocation, &context, &owner)?;
        let managed = ManagedUpstream::new(
            Arc::clone(&invocation.account),
            Arc::clone(&self.adapter.target),
            invocation.context.execution_effects(),
            Arc::clone(&self.adapter.connections),
            owner,
            previous
                .as_ref()
                .and_then(|state| state.connection.as_deref()),
            declaration.transport == UpstreamTransport::WebSocket,
        )
        .map_err(|error| fault_error(error, UpstreamSendState::NotSent))?;
        let extension_scope = invocation
            .context
            .extension_scope()
            .extending(self.adapter.instance_id.clone())
            .ok_or_else(invalid)?;
        let request_body_limit = invocation
            .context
            .request_body_limit()
            .map(Ok)
            .unwrap_or_else(|| self.adapter.callbacks.request_body_limit())
            .map_err(|error| fault_error(error, UpstreamSendState::NotSent))?;
        let scope = self
            .adapter
            .callbacks
            .prepare_upstream(
                &context,
                Arc::clone(&managed),
                extension_scope,
                request_body_limit,
            )
            .map_err(|error| fault_error(error, UpstreamSendState::NotSent))?;
        let upstream_model = invocation.metadata.upstream_model().ok_or_else(invalid)?;
        let request = UpstreamAdapterRequest {
            adapter_id: declaration.id.clone(),
            provider: declaration.provider,
            upstream_model: upstream_model.as_str().to_owned(),
            client_key_id: invocation.context.client_api_key_ref().as_str().to_owned(),
            account_id: invocation.account.account_id().as_str().to_owned(),
            credential_revision: invocation.account.credential_revision().get(),
            protocol: invocation.operation.protocol().to_owned(),
            client_transport: invocation.context.client_transport().as_str().to_owned(),
            fast_mode: invocation
                .context
                .fast_mode_for_account(invocation.account.account_id(), upstream_model.as_str())
                .as_str()
                .to_owned(),
            request_elapsed_ms: u64::try_from(
                invocation.context.timing_started_at().elapsed().as_millis(),
            )
            .unwrap_or(u64::MAX),
            headers: invocation
                .headers
                .iter()
                .map(|header| (header.name().to_owned(), header.value().to_vec()))
                .collect(),
            continuation: previous.map(|state| state.continuation),
        };
        let body = invocation
            .operation
            .middleware_body()
            .map_err(|source| invalid().with_source(source))?;
        if body.len() > gateway_plugin_sdk::call::model::request_payload_limit(request_body_limit) {
            return Err(fault_error(
                crate::callback::request_limits::too_large(),
                UpstreamSendState::NotSent,
            ));
        }
        let payload = request
            .encode(body.to_vec())
            .map_err(|source| invalid().with_source(source))?;
        invocation.context.trace().record("plugin.upstream", serde_json::json!({ "instanceId": self.adapter.instance_id, "adapterId": declaration.id, "generation": context.generation, "transport": declaration.transport.as_str() }));
        let mut stream = tokio::select! {
            biased;
            () = invocation.context.cancellation().cancelled() => return Err(ProviderError::new(ProviderErrorKind::Cancelled, managed.send_state.get())),
            result = self.adapter.session.call_stream(EXECUTE_METHOD, context.clone(), serde_json::json!({}), payload) => result.map_err(|error| rpc_error(error, managed.send_state.get()))?,
        };
        // 后续只消费事件流，初始附带数据不应随长连接保留
        stream.initial.result = serde_json::Value::Null;
        stream.initial.payload = Vec::new();
        Ok(ActiveCall {
            context,
            stream,
            managed,
            _scope: scope,
        })
    }
}

fn previous_continuation(
    adapter: &PluginUpstreamAdapter,
    invocation: &UpstreamAdapterInvocation,
    context: &CallContext,
    owner: &ConnectionOwner,
) -> Result<Option<StoredContinuation>, ProviderError> {
    let invalid = || invalid(UpstreamSendState::NotSent);
    let Some(state) = invocation
        .operation
        .provider_session_state(adapter.declaration.provider.as_str())
    else {
        return if invocation.context.continuation().is_some() {
            Err(invalid())
        } else {
            Ok(None)
        };
    };
    let expected = extension_owner(
        adapter,
        context,
        state
            .extension_owner()
            .is_some_and(|owner| owner.connection_local),
    );
    if state.extension_owner() != Some(&expected) {
        return Err(invalid());
    }
    let stored: StoredContinuation =
        serde_json::from_value(serde_json::Value::Object(state.payload().clone()))
            .map_err(|source| invalid().with_source(source))?;
    if stored.client_key_id != owner.client_key_id
        || stored.account_id != owner.account_id
        || stored.credential_revision != owner.credential_revision
        || (stored.continuation.scope == ContinuationScope::ConnectionLocal)
            != stored.connection.is_some()
        || expected.connection_local != stored.connection.is_some()
    {
        return Err(invalid());
    }
    Ok(Some(stored))
}

async fn attach_continuation(
    adapter: &PluginUpstreamAdapter,
    invocation: &UpstreamAdapterInvocation,
    active: &ActiveCall,
    decoded: &mut DecodedEvent,
) -> Result<(), ProviderError> {
    let invalid = || invalid(active.managed.send_state.get());
    let Some(continuation) = decoded.continuation.take() else {
        if invocation
            .operation
            .provider_session_state(adapter.declaration.provider.as_str())
            .is_some()
        {
            return Err(invalid());
        }
        return Ok(());
    };
    if continuation.upstream_response_id.is_empty()
        || continuation.upstream_response_id.len() > 512
        || serde_json::to_vec(&continuation)
            .map_err(|source| invalid().with_source(source))?
            .len()
            > 32 * 1024
    {
        return Err(invalid());
    }
    let local = continuation.scope == ContinuationScope::ConnectionLocal;
    let connection = if local {
        Some(
            active
                .managed
                .retain_connection()
                .await
                .map_err(|error| fault_error(error, active.managed.send_state.get()))?,
        )
    } else {
        None
    };
    let state = StoredContinuation {
        continuation,
        connection,
        client_key_id: invocation.context.client_api_key_ref().as_str().to_owned(),
        account_id: invocation.account.account_id().as_str().to_owned(),
        credential_revision: invocation.account.credential_revision().get(),
    };
    let serde_json::Value::Object(payload) =
        serde_json::to_value(state).map_err(|source| invalid().with_source(source))?
    else {
        return Err(invalid());
    };
    let state = ProviderSessionState::new(adapter.declaration.provider.as_str(), payload)
        .map_err(|source| invalid().with_source(source))?
        .with_extension_owner(extension_owner(adapter, &active.context, local));
    decoded.event.attach_session_update(state);
    Ok(())
}

fn extension_owner(
    adapter: &PluginUpstreamAdapter,
    context: &CallContext,
    connection_local: bool,
) -> ExtensionSessionOwner {
    ExtensionSessionOwner {
        instance_id: adapter.instance_id.clone(),
        contribution_id: adapter.contribution_id.clone(),
        adapter_id: adapter.declaration.id.clone(),
        generation: context.generation,
        incarnation: context.incarnation.clone(),
        connection_local,
    }
}
