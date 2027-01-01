//! 插件中间件回调的调用状态、单次 next 与资源回收

mod body;
mod headers;

use futures::future::BoxFuture;
use gateway_core::routing::request_settings::RequestSettings;
use std::sync::{Arc, Mutex};

pub(crate) trait MiddlewareCallback: Send + Sync {
    fn request_settings(&self) -> Option<RequestSettings> {
        None
    }

    fn http_resources(&self) -> Option<Arc<super::http::middleware::resources::Resources>> {
        None
    }

    fn invoke(
        self: Arc<Self>,
        method: String,
        params: serde_json::Value,
        payload: Vec<u8>,
    ) -> BoxFuture<'static, Result<crate::RpcReply, gateway_plugin_sdk::PluginFault>>;
}

impl MiddlewareCallback for MiddlewareInvocation {
    fn request_settings(&self) -> Option<RequestSettings> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .settings
            .clone()
    }

    fn invoke(
        self: Arc<Self>,
        method: String,
        params: serde_json::Value,
        payload: Vec<u8>,
    ) -> BoxFuture<'static, Result<crate::RpcReply, gateway_plugin_sdk::PluginFault>> {
        Box::pin(async move { self.call(&method, params, payload).await })
    }
}

use bytes::Bytes;
use gateway_core::engine::{
    execution::ClientTransport,
    middleware::{
        MiddlewareBody, MiddlewareContext, MiddlewareError, MiddlewareFraming, MiddlewareHeader,
        MiddlewareNext, MiddlewareRequest, MiddlewareResponseEnvelope,
    },
};
use gateway_plugin_sdk::{
    ErrorCode, PluginFault,
    call::middleware::{
        BODY_CLOSE_METHOD, BODY_FACTS_METHOD, BODY_READ_METHOD, MiddlewareBodyClose,
        MiddlewareBodyCloseResult, MiddlewareBodyFacts, MiddlewareBodyFactsResult,
        MiddlewareBodyFraming, MiddlewareBodyHandle, MiddlewareBodyRead, MiddlewareBodyReadResult,
        MiddlewareHeader as WireHeader, MiddlewareNextRequest, MiddlewareNextResponse,
        MiddlewareRequestBody, MiddlewareResponseBody, MiddlewareResponseHead, NEXT_METHOD,
    },
    call::model::MAX_EXECUTION_PAYLOAD_BYTES,
};

use crate::RpcReply;

use super::PluginCallbacks;
use body::BodyResource;
pub(crate) use body::MiddlewareBodyAuthority;
use headers::{apply_header_mutations, wire_headers};

fn request_feature(
    feature: gateway_plugin_sdk::call::middleware::RequestFeature,
) -> gateway_core::operation::Feature {
    use gateway_core::operation::Feature;
    use gateway_plugin_sdk::call::middleware::RequestFeature as Wire;
    match feature {
        Wire::Tools => Feature::Tools,
        Wire::Vision => Feature::Vision,
        Wire::Reasoning => Feature::Reasoning,
        Wire::JsonSchema => Feature::JsonSchema,
    }
}

// next 的错误会投影给插件，宿主仍需保留原始类型、发送状态与错误链
pub(crate) struct DownstreamError<E = MiddlewareError>(Mutex<Option<E>>);

impl<E> Default for DownstreamError<E> {
    fn default() -> Self {
        Self(Mutex::new(None))
    }
}

impl<E> DownstreamError<E> {
    pub(super) fn record(&self, error: E) {
        let mut stored = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if stored.is_none() {
            *stored = Some(error);
        }
    }

    pub(crate) fn take(&self) -> Option<E> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    pub(crate) fn or(&self, error: E) -> E {
        self.take().unwrap_or(error)
    }
}

impl DownstreamError {
    pub(super) fn capture(&self, error: MiddlewareError) -> PluginFault {
        let fault = super::error::middleware(&error);
        self.record(error);
        fault
    }

    pub(crate) fn rpc_failure(&self, error: crate::RpcError) -> MiddlewareError {
        self.take()
            .unwrap_or_else(|| super::error::rpc_middleware(error))
    }

    pub(crate) fn invalid_response(&self) -> MiddlewareError {
        self.or(MiddlewareError::InvalidState)
    }

    pub(crate) fn resolve<T>(
        &self,
        result: Result<T, crate::RpcError>,
    ) -> Result<T, MiddlewareError> {
        if let Some(error) = self.take() {
            return Err(error);
        }
        result.map_err(super::error::rpc_middleware)
    }
}

pub(crate) struct MiddlewareInvocation {
    instance_id: String,
    capabilities_allowed: bool,
    transport: ClientTransport,
    state: Mutex<InvocationState>,
    pub(crate) downstream_error: Arc<DownstreamError>,
}

pub(crate) struct MiddlewareBinding {
    callbacks: Arc<PluginCallbacks>,
    resource_scope_id: String,
    invocation: Arc<dyn MiddlewareCallback>,
    _scope: Arc<super::CallbackScope>,
}

struct InvocationState {
    closed: bool,
    // next 一次取走续体和请求，后续宿主回调只需当前设置
    next: Option<(MiddlewareNext, MiddlewareRequest)>,
    settings: Option<RequestSettings>,
    response: Option<DownstreamResponse>,
}

struct DownstreamResponse {
    id: String,
    protocol: String,
    status: u16,
    headers: Vec<MiddlewareHeader>,
    body_handle: String,
    body: Arc<BodyResource>,
    envelope: Option<MiddlewareResponseEnvelope>,
}

pub(crate) struct MiddlewareCompletion {
    pub(crate) protocol: String,
    pub(crate) status: u16,
    pub(crate) headers: Vec<MiddlewareHeader>,
    pub(crate) body: MiddlewareCompletionBody,
    pub(crate) envelope: Option<MiddlewareResponseEnvelope>,
}

pub(crate) enum MiddlewareCompletionBody {
    Empty,
    PassThrough(Box<dyn MiddlewareBody>),
    Stream {
        framing: MiddlewareFraming,
        downstream: Option<MiddlewareBodyAuthority>,
    },
}

impl MiddlewareInvocation {
    pub(crate) fn settings(&self) -> Result<serde_json::Value, PluginFault> {
        serde_json::to_value(
            self.request_settings()
                .and_then(|settings| settings.execution_values()),
        )
        .map_err(|_| invalid())
    }

    pub(crate) fn settings_sources(&self) -> serde_json::Value {
        self.request_settings()
            .map_or(serde_json::Value::Null, |settings| settings.inspect())
    }
    pub(crate) fn new(
        context: &MiddlewareContext,
        request: MiddlewareRequest,
        next: MiddlewareNext,
        instance_id: String,
    ) -> Arc<Self> {
        Arc::new(Self {
            instance_id,
            capabilities_allowed: context.mount()
                == gateway_core::engine::middleware::MiddlewareMount::Request
                && context.operation() == Some(gateway_core::operation::OperationKind::Generate),
            transport: context.transport(),
            state: Mutex::new(InvocationState {
                closed: false,
                settings: request.settings().cloned(),
                next: Some((next, request)),
                response: None,
            }),
            downstream_error: Arc::default(),
        })
    }

    pub(crate) fn request_parts(
        request: &MiddlewareRequest,
        omit_body: bool,
    ) -> Result<(String, Vec<WireHeader>, Bytes), PluginFault> {
        Ok((
            request.protocol().to_owned(),
            wire_headers(request.headers())?,
            if omit_body {
                Bytes::new()
            } else {
                request.body().clone()
            },
        ))
    }

    pub(crate) fn close(&self) {
        let body = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.closed = true;
            state.response.take().map(|response| response.body)
        };
        if let Some(body) = body {
            body.close_detached();
        }
    }

    pub(crate) async fn call(
        self: &Arc<Self>,
        method: &str,
        params: serde_json::Value,
        payload: Vec<u8>,
    ) -> Result<RpcReply, PluginFault> {
        match method {
            NEXT_METHOD => self.call_next(params, payload).await,
            BODY_READ_METHOD => self.call_body_read(params, payload).await,
            BODY_FACTS_METHOD => self.call_body_facts(params, payload).await,
            BODY_CLOSE_METHOD => self.call_body_close(params, payload).await,
            _ => Err(PluginFault::new(
                ErrorCode::Unsupported,
                "middleware method is unsupported",
            )),
        }
    }

    async fn call_next(
        self: &Arc<Self>,
        params: serde_json::Value,
        payload: Vec<u8>,
    ) -> Result<RpcReply, PluginFault> {
        let request: MiddlewareNextRequest =
            serde_json::from_value(params).map_err(|_| invalid())?;
        let (next, original) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.closed {
                return Err(conflict());
            }
            state.next.take().ok_or_else(conflict)?
        };
        let settings_changed = request.settings.is_some();
        let request = self.apply_next_request(original, request, payload)?;
        if settings_changed {
            self.state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .settings = request.settings().cloned();
        }
        let response = next
            .run(request)
            .await
            .map_err(|error| self.downstream_error.capture(error))?;
        let (protocol, status, headers, body, envelope) = response.into_parts();
        validate_protocol(&protocol)?;
        validate_status(status)?;
        let response_headers = wire_headers(&headers)?;
        let metadata = envelope
            .as_ref()
            .map(|envelope| Box::new(super::facts::metadata(envelope.metadata())));
        let expected_framing = framing_for_response(self.transport, status);
        let response_id = uuid::Uuid::new_v4().to_string();
        let body_handle = uuid::Uuid::new_v4().to_string();
        let body = BodyResource::new(expected_framing, Arc::clone(&self.downstream_error), body);
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.closed || state.response.is_some() {
                drop(state);
                body.close_detached();
                return Err(resource_unavailable());
            }
            state.response = Some(DownstreamResponse {
                id: response_id.clone(),
                protocol: protocol.clone(),
                status,
                headers,
                body_handle: body_handle.clone(),
                body,
                envelope,
            });
        }
        let result = MiddlewareNextResponse {
            metadata,
            response: response_id,
            protocol,
            status,
            headers: response_headers,
            body: Some(MiddlewareBodyHandle {
                handle: body_handle,
                framing: wire_framing(expected_framing),
            }),
        };
        Ok(RpcReply {
            result: serde_json::to_value(result).map_err(|_| invalid())?,
            payload: Vec::new(),
        })
    }

    fn apply_next_request(
        &self,
        mut original: MiddlewareRequest,
        request: MiddlewareNextRequest,
        payload: Vec<u8>,
    ) -> Result<MiddlewareRequest, PluginFault> {
        if let Some(settings) = request.settings {
            let current = original.settings().ok_or_else(|| {
                PluginFault::new(
                    ErrorCode::InvalidInput,
                    "execution settings are not available at this middleware boundary",
                )
            })?;
            let values = serde_json::from_value(settings).map_err(|_| invalid())?;
            let updated = current
                .replace_execution(&values, &self.instance_id)
                .map_err(|_| invalid())?;
            original = original.with_settings(updated);
        }
        if request.body == MiddlewareRequestBody::Preserve
            && payload.is_empty()
            && request.protocol.is_none()
            && request.header_mutations.is_empty()
            && request.capabilities.is_none()
        {
            return Ok(original);
        }
        let declaration = request
            .capabilities
            .map(|declaration| {
                if !self.capabilities_allowed {
                    return Err(invalid());
                }
                if request.body != MiddlewareRequestBody::Replace {
                    return Err(invalid());
                }
                let handled = declaration
                    .handled
                    .iter()
                    .copied()
                    .map(request_feature)
                    .collect::<std::collections::BTreeSet<_>>();
                let required = declaration
                    .required
                    .iter()
                    .copied()
                    .map(request_feature)
                    .collect::<std::collections::BTreeSet<_>>();
                if handled.len() != declaration.handled.len()
                    || required.len() != declaration.required.len()
                {
                    return Err(invalid());
                }
                Ok(
                    gateway_core::engine::middleware::MiddlewareCapabilityDeclaration {
                        handled,
                        required,
                    },
                )
            })
            .transpose()?;
        let protocol = if let Some(replacement) = request.protocol {
            validate_protocol(&replacement)?;
            replacement
        } else {
            original.protocol().to_owned()
        };
        let mut headers = original.headers().to_vec();
        if !request.header_mutations.is_empty() {
            apply_header_mutations(&mut headers, &request.header_mutations)?;
        }
        let body = match request.body {
            MiddlewareRequestBody::Preserve if payload.is_empty() => original.body().clone(),
            MiddlewareRequestBody::Preserve => return Err(invalid()),
            MiddlewareRequestBody::Replace => Bytes::from(payload),
        };
        original
            .replace_parts(protocol, headers, body, declaration)
            .map_err(|_| invalid())
    }

    async fn call_body_facts(
        &self,
        params: serde_json::Value,
        payload: Vec<u8>,
    ) -> Result<RpcReply, PluginFault> {
        if !payload.is_empty() {
            return Err(invalid());
        }
        let request: MiddlewareBodyFacts = serde_json::from_value(params).map_err(|_| invalid())?;
        let facts = self.body(&request.handle)?.facts(request.source_id).await?;
        let present = facts.is_some();
        Ok(RpcReply {
            result: serde_json::to_value(MiddlewareBodyFactsResult { present })
                .map_err(|_| invalid())?,
            payload: facts.unwrap_or_default(),
        })
    }

    async fn call_body_read(
        &self,
        params: serde_json::Value,
        payload: Vec<u8>,
    ) -> Result<RpcReply, PluginFault> {
        if !payload.is_empty() {
            return Err(invalid());
        }
        let request: MiddlewareBodyRead = serde_json::from_value(params).map_err(|_| invalid())?;
        let maximum = usize::try_from(request.maximum_bytes).map_err(|_| invalid())?;
        if !(1..=MAX_EXECUTION_PAYLOAD_BYTES).contains(&maximum) {
            return Err(invalid());
        }
        let body = self.body(&request.handle)?;
        let frame = body.read(maximum).await?;
        let (result, payload) = match frame {
            Some(frame) => (
                MiddlewareBodyReadResult {
                    framing: wire_framing(frame.framing),
                    source_id: frame.source_id,
                    eof: false,
                    terminal: frame.terminal,
                },
                frame.bytes.to_vec(),
            ),
            None => (
                MiddlewareBodyReadResult {
                    framing: wire_framing(body.expected_framing()),
                    source_id: 0,
                    eof: true,
                    terminal: false,
                },
                Vec::new(),
            ),
        };
        Ok(RpcReply {
            result: serde_json::to_value(result).map_err(|_| invalid())?,
            payload,
        })
    }

    async fn call_body_close(
        &self,
        params: serde_json::Value,
        payload: Vec<u8>,
    ) -> Result<RpcReply, PluginFault> {
        if !payload.is_empty() {
            return Err(invalid());
        }
        let request: MiddlewareBodyClose = serde_json::from_value(params).map_err(|_| invalid())?;
        let body = self.body(&request.handle)?;
        body.close().await;
        Ok(RpcReply {
            result: serde_json::to_value(MiddlewareBodyCloseResult {}).map_err(|_| invalid())?,
            payload: Vec::new(),
        })
    }

    fn body(&self, handle: &str) -> Result<Arc<BodyResource>, PluginFault> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let response = state.response.as_ref().ok_or_else(resource_unavailable)?;
        if state.closed || response.body_handle != handle {
            return Err(resource_unavailable());
        }
        Ok(Arc::clone(&response.body))
    }

    pub(crate) async fn resolve_response(
        &self,
        response: MiddlewareResponseHead,
    ) -> Result<MiddlewareCompletion, MiddlewareError> {
        let downstream = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match response.response.as_deref() {
                Some(id) => {
                    let stored = state
                        .response
                        .as_mut()
                        .ok_or(MiddlewareError::InvalidState)?;
                    if stored.id != id {
                        return Err(MiddlewareError::InvalidState);
                    }
                    Some((
                        stored.protocol.clone(),
                        stored.status,
                        stored.headers.clone(),
                        stored.body_handle.clone(),
                        Arc::clone(&stored.body),
                        stored.envelope.take(),
                    ))
                }
                None => {
                    if state.response.is_some() {
                        return Err(MiddlewareError::InvalidState);
                    }
                    None
                }
            }
        };
        let (mut protocol, mut status, mut headers) = match &downstream {
            Some((protocol, status, headers, ..)) => (protocol.clone(), *status, headers.clone()),
            None => (
                response
                    .protocol
                    .clone()
                    .ok_or(MiddlewareError::InvalidState)?,
                response.status.ok_or(MiddlewareError::InvalidState)?,
                Vec::new(),
            ),
        };
        if let Some(replacement) = response.protocol {
            validate_protocol(&replacement).map_err(|_| MiddlewareError::InvalidState)?;
            protocol = replacement;
        }
        if let Some(replacement) = response.status {
            validate_status(replacement).map_err(|_| MiddlewareError::InvalidState)?;
            status = replacement;
        }
        if !response.header_mutations.is_empty() {
            apply_header_mutations(&mut headers, &response.header_mutations)
                .map_err(|_| MiddlewareError::InvalidState)?;
        }
        let body = match response.body {
            MiddlewareResponseBody::PassThrough { body } => {
                let (_, _, _, body_handle, stored_body, _) =
                    downstream.as_ref().ok_or(MiddlewareError::InvalidState)?;
                if body_handle != &body.handle
                    || wire_framing(stored_body.expected_framing()) != body.framing
                {
                    return Err(MiddlewareError::InvalidState);
                }
                MiddlewareCompletionBody::PassThrough(
                    stored_body
                        .take_unread()
                        .await
                        .ok_or(MiddlewareError::InvalidState)?,
                )
            }
            MiddlewareResponseBody::Empty => {
                // 调用过 next 后不能靠关闭下游流伪装成已完成；需要丢弃正文时也必须
                // 通过 preserving mapper 拉取到底，才能保留计量、终态和取消合同
                if downstream.is_some() {
                    return Err(MiddlewareError::InvalidState);
                }
                MiddlewareCompletionBody::Empty
            }
            MiddlewareResponseBody::Stream { framing } => {
                let framing = core_framing(framing);
                let expected = downstream.as_ref().map_or_else(
                    || framing_for_response(self.transport, status),
                    |(_, _, _, _, body, _)| body.expected_framing(),
                );
                if framing != expected {
                    return Err(MiddlewareError::InvalidState);
                }
                MiddlewareCompletionBody::Stream {
                    framing,
                    downstream: downstream.as_ref().map(|(_, _, _, _, body, _)| {
                        MiddlewareBodyAuthority::new(Arc::clone(body))
                    }),
                }
            }
        };
        Ok(MiddlewareCompletion {
            protocol,
            status,
            headers,
            body,
            envelope: downstream.and_then(|(_, _, _, _, _, envelope)| envelope),
        })
    }
}

impl MiddlewareBinding {
    pub(super) fn new(
        callbacks: Arc<PluginCallbacks>,
        resource_scope_id: String,
        invocation: Arc<dyn MiddlewareCallback>,
        scope: Arc<super::CallbackScope>,
    ) -> Self {
        Self {
            callbacks,
            resource_scope_id,
            invocation,
            _scope: scope,
        }
    }
}

impl Drop for MiddlewareBinding {
    fn drop(&mut self) {
        self.callbacks
            .unbind_middleware(&self.resource_scope_id, &self.invocation);
    }
}

impl Drop for MiddlewareInvocation {
    fn drop(&mut self) {
        self.close();
    }
}

fn validate_protocol(protocol: &str) -> Result<(), PluginFault> {
    if protocol.is_empty() || protocol.len() > 64 || protocol.chars().any(char::is_control) {
        return Err(invalid());
    }
    Ok(())
}

fn validate_status(status: u16) -> Result<(), PluginFault> {
    if !(100..=599).contains(&status) {
        return Err(invalid());
    }
    Ok(())
}

const fn framing_for_response(transport: ClientTransport, status: u16) -> MiddlewareFraming {
    match transport {
        // WebSocket 的失败也作为 JSON 消息交付，不使用 HTTP 错误正文的字节流边界
        ClientTransport::WebSocket => MiddlewareFraming::JsonDocument,
        _ if status < 200 || status >= 300 => MiddlewareFraming::RawBytes,
        ClientTransport::HttpSse => MiddlewareFraming::SseEvent,
        ClientTransport::HttpJson
        | ClientTransport::InternalProbe
        | ClientTransport::InternalPlugin => MiddlewareFraming::JsonDocument,
    }
}

const fn wire_framing(framing: MiddlewareFraming) -> MiddlewareBodyFraming {
    match framing {
        MiddlewareFraming::JsonDocument => MiddlewareBodyFraming::JsonDocument,
        MiddlewareFraming::SseEvent => MiddlewareBodyFraming::SseEvent,
        MiddlewareFraming::RawBytes => MiddlewareBodyFraming::RawBytes,
    }
}

pub(crate) const fn core_framing(framing: MiddlewareBodyFraming) -> MiddlewareFraming {
    match framing {
        MiddlewareBodyFraming::JsonDocument => MiddlewareFraming::JsonDocument,
        MiddlewareBodyFraming::SseEvent => MiddlewareFraming::SseEvent,
        MiddlewareBodyFraming::RawBytes => MiddlewareFraming::RawBytes,
    }
}

fn resource_unavailable() -> PluginFault {
    PluginFault::new(ErrorCode::Conflict, "middleware resource is unavailable")
}

fn invalid() -> PluginFault {
    PluginFault::new(ErrorCode::InvalidInput, "middleware input is invalid")
}

fn conflict() -> PluginFault {
    PluginFault::new(ErrorCode::Conflict, "middleware next was already consumed")
}
