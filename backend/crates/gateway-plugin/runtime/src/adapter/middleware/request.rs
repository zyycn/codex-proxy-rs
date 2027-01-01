//! 请求与尝试中间件的 RPC 调用与响应正文生命周期

use std::sync::Arc;

use bytes::Bytes;
use futures::future::BoxFuture;
use gateway_core::engine::middleware::{
    MiddlewareBody, MiddlewareContext, MiddlewareError, MiddlewareFrame, MiddlewareFraming,
    MiddlewareMount, MiddlewareNext, MiddlewareRequest, MiddlewareResponse,
};
use gateway_plugin_sdk::{
    Stage,
    call::middleware::{
        HANDLE_METHOD, MiddlewareBodyDisposition, MiddlewareBodyFrame,
        MiddlewareMount as WireMiddlewareMount, MiddlewareRequestHead, MiddlewareResponseHead,
        MiddlewareTransport as WireMiddlewareTransport,
    },
};
use gateway_protocol::openai::sse::{parse_sse_events, sse_frame_end};

use crate::{
    RpcError, RpcStream,
    callback::{MiddlewareBodyAuthority, MiddlewareCompletionBody, MiddlewareInvocation},
};

use super::MiddlewareEntry;

const MAXIMUM_MAPPED_FRAMES_PER_SOURCE: usize = 64;
const MAXIMUM_MAPPED_BYTES_PER_SOURCE: usize = 8 * 1024 * 1024;

pub(super) async fn invoke(
    entry: Arc<MiddlewareEntry>,
    context: MiddlewareContext,
    request: MiddlewareRequest,
    next: MiddlewareNext,
) -> Result<MiddlewareResponse, MiddlewareError> {
    let ports = entry.invocation.as_ref().ok_or(MiddlewareError::Fault)?;
    if context.deadline().is_elapsed() || context.cancellation().is_cancelled() {
        return Err(MiddlewareError::Fault);
    }
    let (protocol, headers, payload) =
        MiddlewareInvocation::request_parts(&request, ports.omit_body)
            .map_err(|_| MiddlewareError::InvalidState)?;
    let invocation = MiddlewareInvocation::new(&context, request, next, entry.instance_id.clone());
    let (stage, mount) = match entry.mount {
        MiddlewareMount::Request => (Stage::Request, WireMiddlewareMount::Request),
        MiddlewareMount::Attempt => (Stage::Attempt, WireMiddlewareMount::Attempt),
        _ => return Err(MiddlewareError::InvalidState),
    };
    let mut call_context = ports.session.context(
        stage,
        context.deadline().bounded(ports.session.budget(stage)),
    );
    call_context.resource_stream = true;
    call_context.request = crate::adapter::request_context(context.extension_scope().request());
    call_context.request_id = Some(context.request_id().as_str().to_owned());
    call_context.attempt_id = context
        .attempt_index()
        .map(|index| format!("{}:{index}", context.request_id().as_str()));
    call_context.account_id = context
        .account_id()
        .map(|account| account.as_str().to_owned());
    let scope = ports
        .callbacks
        .prepare_data_plane(
            &call_context,
            context.execution_effects(),
            context.extension_scope().clone(),
            context.plan(),
            context.cancellation().clone(),
            context.request_body_limit(),
        )
        .map_err(|_| MiddlewareError::Fault)?;
    let _binding = ports.callbacks.bind_middleware(
        call_context.resource_scope_id.clone(),
        invocation.clone(),
        scope,
    )?;
    let head = MiddlewareRequestHead {
        body_omitted: ports.omit_body,
        settings_sources: invocation.settings_sources(),
        settings: invocation
            .settings()
            .map_err(|_| MiddlewareError::InvalidState)?,
        client_key_id: context.client_key_id().as_str().to_owned(),
        account_group_ids: context
            .account_group_ids()
            .iter()
            .map(|id| id.as_str().to_owned())
            .collect(),
        request_id: context.request_id().as_str().to_owned(),
        mount,
        attempt_index: context.attempt_index().map(std::num::NonZeroU32::get),
        operation: context.operation().map_or_else(
            || "query".to_owned(),
            |operation| operation.as_str().to_owned(),
        ),
        protocol,
        endpoint: context.endpoint().to_owned(),
        transport: wire_transport(context.transport()),
        provider: context
            .provider()
            .map(|provider| provider.as_str().to_owned()),
        model: context.model().map(str::to_owned),
        account_relation: super::wire_account_relation(context.account_relation()),
        account_id: context
            .account_id()
            .map(|account| account.as_str().to_owned()),
        headers,
    };
    let result = tokio::select! {
        biased;
        () = context.cancellation().cancelled() => return Err(MiddlewareError::Fault),
        () = context.deadline().wait() => return Err(gateway_core::error::GatewayError::new(
            gateway_core::error::GatewayErrorKind::Timeout,
            "Request deadline elapsed.",
        ).into()),
        result = ports.session.call_stream(
            HANDLE_METHOD,
            call_context,
            serde_json::to_value(head).map_err(|_| MiddlewareError::InvalidState)?,
            payload,
        ) => result,
    };
    let mut stream = invocation.downstream_error.resolve(result)?;
    let completion = async {
        if !stream.initial.payload.is_empty() {
            return Err(MiddlewareError::InvalidState);
        }
        let response: MiddlewareResponseHead =
            serde_json::from_value(std::mem::take(&mut stream.initial.result))
                .map_err(|_| MiddlewareError::InvalidState)?;
        invocation.resolve_response(response).await
    }
    .await;
    if let Some(span) = stream.span() {
        let decision = match completion.as_ref().map(|value| &value.body) {
            Ok(MiddlewareCompletionBody::PassThrough(_)) => "pass_through",
            Ok(MiddlewareCompletionBody::Empty) => "empty",
            Ok(MiddlewareCompletionBody::Stream {
                downstream: Some(_),
                ..
            }) => "map_stream",
            Ok(MiddlewareCompletionBody::Stream {
                downstream: None, ..
            }) => "respond",
            Err(_) => "invalid",
        };
        span.decision(serde_json::json!({"decision": decision}));
    }
    let completion = completion?;
    let body: Box<dyn MiddlewareBody> = match completion.body {
        MiddlewareCompletionBody::PassThrough(body) => {
            drain_empty_stream(stream, &invocation).await?;
            body
        }
        MiddlewareCompletionBody::Empty => {
            drain_empty_stream(stream, &invocation).await?;
            Box::new(EmptyMiddlewareBody)
        }
        MiddlewareCompletionBody::Stream {
            framing,
            downstream,
        } => Box::new(PluginMiddlewareBody {
            stream: Some(stream),
            framing,
            next_source_id: 0,
            active_source: None,
            active_output_count: 0,
            active_output_bytes: 0,
            pending_transformed: false,
            downstream,
            invocation,
        }),
    };
    let response = MiddlewareResponse::new(
        completion.protocol,
        completion.status,
        completion.headers,
        body,
    );
    Ok(match completion.envelope {
        Some(envelope) => response.with_envelope(envelope),
        None => response,
    })
}

async fn drain_empty_stream(
    mut stream: RpcStream,
    invocation: &MiddlewareInvocation,
) -> Result<(), MiddlewareError> {
    validate_terminal_end(stream.next().await, invocation)
}

struct EmptyMiddlewareBody;

impl MiddlewareBody for EmptyMiddlewareBody {
    fn next_frame(&mut self) -> BoxFuture<'_, Result<Option<MiddlewareFrame>, MiddlewareError>> {
        Box::pin(async { Ok(None) })
    }

    fn close(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async {})
    }
}

struct PluginMiddlewareBody {
    stream: Option<RpcStream>,
    framing: MiddlewareFraming,
    next_source_id: u64,
    active_source: Option<u64>,
    active_output_count: usize,
    active_output_bytes: usize,
    pending_transformed: bool,
    downstream: Option<MiddlewareBodyAuthority>,
    invocation: Arc<MiddlewareInvocation>,
}

impl MiddlewareBody for PluginMiddlewareBody {
    fn next_frame(&mut self) -> BoxFuture<'_, Result<Option<MiddlewareFrame>, MiddlewareError>> {
        Box::pin(async move {
            if let Some(error) = self.invocation.downstream_error.take() {
                self.stream.take();
                return Err(error);
            }
            loop {
                let Some(stream) = self.stream.as_mut() else {
                    return Ok(None);
                };
                let chunk = match self
                    .invocation
                    .downstream_error
                    .resolve(stream.next().await)
                {
                    Ok(chunk) => chunk,
                    Err(error) => {
                        self.stream.take();
                        return Err(error);
                    }
                };
                let Some(chunk) = chunk else {
                    self.stream.take();
                    if self.active_source.is_some()
                        || self.pending_transformed
                        || match &self.downstream {
                            Some(downstream) => downstream.has_pending_sources().await,
                            None => false,
                        }
                    {
                        return Err(MiddlewareError::InvalidState);
                    }
                    return Ok(None);
                };
                let wire_frame = MiddlewareBodyFrame::decode(&chunk)
                    .map_err(|_| MiddlewareError::InvalidState)?;
                let source_id = wire_frame.source_id();
                let disposition = wire_frame.disposition();
                let frame = match (&self.downstream, disposition) {
                    (None, MiddlewareBodyDisposition::Standalone) => Some(
                        MiddlewareFrame::new(
                            Bytes::from(wire_frame.payload),
                            self.framing,
                            wire_frame.terminal,
                        )
                        .with_transformed(true),
                    ),
                    (Some(_), MiddlewareBodyDisposition::Standalone) | (None, _) => {
                        return Err(MiddlewareError::InvalidState);
                    }
                    (Some(downstream), MiddlewareBodyDisposition::Only)
                    | (Some(downstream), MiddlewareBodyDisposition::Drop) => {
                        if self.active_source.is_some()
                            || source_id != self.next_source_id.saturating_add(1)
                            || wire_frame.payload.len() > MAXIMUM_MAPPED_BYTES_PER_SOURCE
                        {
                            return Err(MiddlewareError::InvalidState);
                        }
                        self.next_source_id = source_id;
                        downstream
                            .resolve_source_output(
                                source_id,
                                disposition,
                                Bytes::from(wire_frame.payload),
                            )
                            .await
                            .map_err(|_| MiddlewareError::InvalidState)?
                    }
                    (Some(downstream), MiddlewareBodyDisposition::First) => {
                        if self.active_source.is_some()
                            || source_id != self.next_source_id.saturating_add(1)
                            || wire_frame.payload.len() > MAXIMUM_MAPPED_BYTES_PER_SOURCE
                        {
                            return Err(MiddlewareError::InvalidState);
                        }
                        self.active_source = Some(source_id);
                        self.active_output_count = 1;
                        self.active_output_bytes = wire_frame.payload.len();
                        downstream
                            .resolve_source_output(
                                source_id,
                                disposition,
                                Bytes::from(wire_frame.payload),
                            )
                            .await
                            .map_err(|_| MiddlewareError::InvalidState)?
                    }
                    (Some(downstream), MiddlewareBodyDisposition::More) => {
                        self.active_output_count = self
                            .active_output_count
                            .checked_add(1)
                            .ok_or(MiddlewareError::InvalidState)?;
                        self.active_output_bytes = self
                            .active_output_bytes
                            .checked_add(wire_frame.payload.len())
                            .ok_or(MiddlewareError::InvalidState)?;
                        if self.active_source != Some(source_id)
                            || self.active_output_count > MAXIMUM_MAPPED_FRAMES_PER_SOURCE
                            || self.active_output_bytes > MAXIMUM_MAPPED_BYTES_PER_SOURCE
                        {
                            return Err(MiddlewareError::InvalidState);
                        }
                        downstream
                            .resolve_source_output(
                                source_id,
                                disposition,
                                Bytes::from(wire_frame.payload),
                            )
                            .await
                            .map_err(|_| MiddlewareError::InvalidState)?
                    }
                    (Some(downstream), MiddlewareBodyDisposition::Last) => {
                        self.active_output_count = self
                            .active_output_count
                            .checked_add(1)
                            .ok_or(MiddlewareError::InvalidState)?;
                        self.active_output_bytes = self
                            .active_output_bytes
                            .checked_add(wire_frame.payload.len())
                            .ok_or(MiddlewareError::InvalidState)?;
                        if self.active_source != Some(source_id)
                            || self.active_output_count > MAXIMUM_MAPPED_FRAMES_PER_SOURCE
                            || self.active_output_bytes > MAXIMUM_MAPPED_BYTES_PER_SOURCE
                        {
                            return Err(MiddlewareError::InvalidState);
                        }
                        self.active_source = None;
                        self.active_output_count = 0;
                        self.active_output_bytes = 0;
                        self.next_source_id = source_id;
                        downstream
                            .resolve_source_output(
                                source_id,
                                disposition,
                                Bytes::from(wire_frame.payload),
                            )
                            .await
                            .map_err(|_| MiddlewareError::InvalidState)?
                    }
                };
                if disposition == MiddlewareBodyDisposition::Drop {
                    self.pending_transformed = true;
                    if let Some(frame) = frame {
                        return Ok(Some(frame.with_transformed(true)));
                    }
                    continue;
                }
                let mut frame = frame.ok_or(MiddlewareError::InvalidState)?;
                // 只有宿主来源事件本就没有 wire 时，空 payload 才是事实帧
                let facts_only = frame.bytes().is_empty()
                    && frame
                        .event()
                        .is_some_and(|event| event.wire_event().is_none());
                // 来源句柄已核对正文与交付归属，未改写的原始内容不依赖 JSON 解析
                if frame.transformed()
                    && !facts_only
                    && !valid_plugin_frame(self.framing, frame.bytes())
                {
                    return Err(MiddlewareError::InvalidState);
                }
                if self.pending_transformed {
                    frame = frame.with_transformed(true);
                    self.pending_transformed = false;
                }
                if frame.terminal() {
                    if self.active_source.is_some()
                        || match &self.downstream {
                            Some(downstream) => downstream.has_pending_sources().await,
                            None => false,
                        }
                    {
                        self.stream.take();
                        return Err(MiddlewareError::InvalidState);
                    }
                    let terminal = stream.next().await;
                    self.stream.take();
                    validate_terminal_end(terminal, &self.invocation)?;
                }
                return Ok(Some(frame));
            }
        })
    }

    fn commit_downstream(
        &mut self,
        client_status_code: Option<u16>,
    ) -> BoxFuture<'_, Result<(), MiddlewareError>> {
        Box::pin(async move {
            match &self.downstream {
                Some(downstream) => downstream.commit_downstream(client_status_code).await,
                None => Ok(()),
            }
        })
    }

    fn record_client_status(
        &mut self,
        client_status_code: u16,
    ) -> BoxFuture<'_, Result<(), MiddlewareError>> {
        Box::pin(async move {
            match &self.downstream {
                Some(downstream) => downstream.record_client_status(client_status_code).await,
                None => Ok(()),
            }
        })
    }

    fn is_finalized(&self) -> bool {
        self.downstream
            .as_ref()
            .is_none_or(MiddlewareBodyAuthority::is_finalized)
    }

    fn close(mut self: Box<Self>) -> BoxFuture<'static, ()> {
        self.stream.take();
        Box::pin(async {})
    }
}

fn validate_terminal_end(
    terminal: Result<Option<Vec<u8>>, RpcError>,
    invocation: &MiddlewareInvocation,
) -> Result<(), MiddlewareError> {
    match invocation.downstream_error.resolve(terminal)? {
        None => Ok(()),
        Some(_) => Err(MiddlewareError::InvalidState),
    }
}

const fn wire_transport(
    transport: gateway_core::engine::execution::ClientTransport,
) -> WireMiddlewareTransport {
    match transport {
        gateway_core::engine::execution::ClientTransport::HttpJson => {
            WireMiddlewareTransport::HttpJson
        }
        gateway_core::engine::execution::ClientTransport::HttpSse => {
            WireMiddlewareTransport::HttpSse
        }
        gateway_core::engine::execution::ClientTransport::WebSocket => {
            WireMiddlewareTransport::WebSocket
        }
        gateway_core::engine::execution::ClientTransport::InternalProbe
        | gateway_core::engine::execution::ClientTransport::InternalPlugin => {
            WireMiddlewareTransport::Internal
        }
    }
}

fn valid_plugin_frame(framing: MiddlewareFraming, bytes: &[u8]) -> bool {
    match framing {
        MiddlewareFraming::JsonDocument => {
            serde_json::from_slice::<serde::de::IgnoredAny>(bytes).is_ok()
        }
        MiddlewareFraming::SseEvent => {
            sse_frame_end(bytes) == Some(bytes.len())
                && std::str::from_utf8(bytes).is_ok_and(|event| parse_sse_events(event).is_ok())
        }
        MiddlewareFraming::RawBytes => true,
    }
}
