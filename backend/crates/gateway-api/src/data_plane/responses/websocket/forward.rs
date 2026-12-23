//! Responses WebSocket 洋葱响应体与串行 transport 交付

use crate::data_plane::generation::DecodedGenerationRequest;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use axum::{extract::ws::Utf8Bytes, http::StatusCode};
use bytes::Bytes;
use futures::future::BoxFuture;
use gateway_core::engine::execution::{ExecutionSession, StartedExecution};
use gateway_core::engine::middleware::{
    MiddlewareBody, MiddlewareError, MiddlewareFrame, MiddlewareFraming, MiddlewareHeader,
    MiddlewareResponse,
};
use gateway_core::engine::response_control::{ResponseControl, ResponseControlUnavailable};
use gateway_core::error::{GatewayError, GatewayErrorKind};
use gateway_core::event::ProviderResponseHeader;
use gateway_core::operation::ProviderSessionState;
use gateway_protocol::openai::OPENAI_PROTOCOL;

use crate::data_plane::error::{gateway_error_contract, gateway_error_from_engine};
use crate::data_plane::middleware::{PendingExecution, StreamDelivery, pending_execution_response};
use crate::data_plane::responses::validation::{
    ResponseValidationFacts, ResponsesDeliveryValidator, WebSocketDelivery, response_error_code,
    websocket_control_error_code,
};

use super::{
    super::{OpenAiResponsesEncoder, ProtocolErrorBody},
    connection::{
        ConnectionEvent, FramePhase, ResponsesWebSocketConnection, WriteContext, WriteOutcome,
    },
    protocol::{
        error_event, initial_engine_error_event, is_response_create, response_metadata_event,
    },
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ForwardOutcome {
    Continue,
    ReconnectIfIdle,
    Disconnect,
}

#[derive(Clone, Default)]
pub(super) struct ConnectionReplaySnapshot {
    last_response_id: Option<String>,
    provider_state: Option<ProviderSessionState>,
}

impl ConnectionReplaySnapshot {
    pub(super) fn prepare(&self, request: DecodedGenerationRequest) -> DecodedGenerationRequest {
        match (
            request.metadata().continuation().previous_response_id(),
            self.last_response_id.as_deref(),
            self.provider_state.as_ref(),
        ) {
            (Some(previous), Some(last), Some(state)) if previous == last => {
                request.with_provider_session_state(state.clone())
            }
            _ => request,
        }
    }

    fn commit(&mut self, capture: &ReplayCaptureHandle, delivered: Option<&str>) -> ForwardOutcome {
        let mut capture = capture
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(id) = capture.response_id.take() else {
            return ForwardOutcome::Continue;
        };
        self.provider_state = capture.provider_state.take();
        let reconnect = delivered == Some(&id) && capture.reconnect_websocket;
        self.last_response_id = Some(id);
        if reconnect {
            ForwardOutcome::ReconnectIfIdle
        } else {
            ForwardOutcome::Continue
        }
    }
}

#[derive(Default)]
pub(super) struct ReplayCapture {
    response_id: Option<String>,
    provider_state: Option<ProviderSessionState>,
    reconnect_websocket: bool,
}

pub(super) type ReplayCaptureHandle = Arc<Mutex<ReplayCapture>>;

pub(super) fn new_replay_capture() -> ReplayCaptureHandle {
    Arc::new(Mutex::new(ReplayCapture::default()))
}

pub(super) async fn execution_response(
    started: StartedExecution,
    capture: ReplayCaptureHandle,
    validation: ResponseValidationFacts,
) -> Result<MiddlewareResponse, MiddlewareError> {
    if !started.stream {
        return Err(MiddlewareError::InvalidState);
    }
    let request_id = Arc::<str>::from(started.request_id.to_string());
    let mut body = WebSocketExecutionBody::new(
        started.session,
        Arc::clone(&request_id),
        Arc::clone(&capture),
        validation,
    );
    if let Err(error) = body.prime().await {
        let headers = body.response_headers().to_vec();
        let status = middleware_error_status(&error);
        let _ = body.record_client_status(status).await;
        if let MiddlewareError::Engine(error) = error {
            let response_headers = headers
                .iter()
                .map(|header| MiddlewareHeader::new(header.name(), header.value().clone()))
                .collect();
            // 失败也要保留会话到洋葱链返回，否则释放会话会取消仍在等待 next 的插件
            return Ok(pending_execution_response(
                OPENAI_PROTOCOL.to_owned(),
                status,
                response_headers,
                MiddlewareFrame::new(
                    Bytes::from(initial_engine_error_event(
                        &error,
                        request_id.as_ref(),
                        &headers,
                    )),
                    MiddlewareFraming::JsonDocument,
                    true,
                ),
                body.execution,
            ));
        }
        Box::new(body).close().await;
        return Err(error);
    }
    let headers = body
        .response_headers()
        .iter()
        .map(|header| MiddlewareHeader::new(header.name(), header.value().clone()))
        .collect();
    Ok(MiddlewareResponse::new(
        OPENAI_PROTOCOL.to_owned(),
        200,
        headers,
        Box::new(body),
    ))
}

pub(super) async fn forward_response(
    connection: &mut ResponsesWebSocketConnection,
    response: MiddlewareResponse,
    request_id: Arc<str>,
    replay: &mut ConnectionReplaySnapshot,
    capture: ReplayCaptureHandle,
    validation: ResponseValidationFacts,
    response_control: &ResponseControl,
) -> ForwardOutcome {
    let (protocol, status, headers, mut body, _) = response.into_parts();
    if protocol != OPENAI_PROTOCOL || StatusCode::from_u16(status).is_err() {
        return fail_body(connection, body, MiddlewareError::InvalidState, &request_id).await;
    }
    let response_headers = headers
        .into_iter()
        .map(|header| {
            let (name, value) = header.into_parts();
            ProviderResponseHeader::new(name, value)
        })
        .collect::<Vec<_>>();
    let mut interrupt = super::interrupt::ResponseInterrupt::default();
    let mut reconnect_after_terminal = false;
    let first = match next_body_input(
        connection,
        body.as_mut(),
        response_control,
        &mut interrupt,
        &request_id,
        false,
        &mut reconnect_after_terminal,
    )
    .await
    {
        BodyInput::Frame(Ok(Some(frame))) => frame,
        BodyInput::Frame(Ok(None)) => {
            return fail_body(connection, body, MiddlewareError::InvalidState, &request_id).await;
        }
        BodyInput::Frame(Err(error)) => {
            return fail_body(connection, body, error, &request_id).await;
        }
        BodyInput::Disconnect => {
            detach_body(body);
            return ForwardOutcome::Disconnect;
        }
    };
    let mut delivery_validator = ResponsesDeliveryValidator::default();
    let first_delivery = match validate_frame(&first, &mut delivery_validator, &validation) {
        Ok(delivery) => delivery,
        Err(error) => return fail_body(connection, body, error, &request_id).await,
    };
    if let Err(error) = body.commit_downstream(None).await {
        return fail_body(connection, body, error, &request_id).await;
    }
    if !send_metadata(
        connection,
        &request_id,
        response_metadata_event(&request_id, &response_headers),
    )
    .await
    {
        detach_body(body);
        return ForwardOutcome::Disconnect;
    }

    let mut first_frame_written = false;
    let mut current = Some((first, first_delivery));
    let mut terminal_write = None;
    loop {
        let (frame, delivery) = match current.take() {
            Some(frame) => frame,
            None => {
                match next_body_input(
                    connection,
                    body.as_mut(),
                    response_control,
                    &mut interrupt,
                    &request_id,
                    terminal_write.is_some(),
                    &mut reconnect_after_terminal,
                )
                .await
                {
                    BodyInput::Frame(Ok(Some(frame))) if terminal_write.is_none() => {
                        match validate_frame(&frame, &mut delivery_validator, &validation) {
                            Ok(delivery) => (frame, delivery),
                            Err(error) => {
                                return fail_body(connection, body, error, &request_id).await;
                            }
                        }
                    }
                    BodyInput::Frame(Ok(None))
                        if terminal_write.is_some() && body.is_finalized() =>
                    {
                        if delivery_validator.finish_websocket_delivery().is_err() {
                            return fail_body(
                                connection,
                                body,
                                MiddlewareError::InvalidState,
                                &request_id,
                            )
                            .await;
                        }
                        let delivered = delivery_validator
                            .completed_response_id()
                            .filter(|_| terminal_write == Some(WriteOutcome::Written));
                        let outcome = replay.commit(&capture, delivered);
                        body.close().await;
                        return if reconnect_after_terminal {
                            ForwardOutcome::ReconnectIfIdle
                        } else {
                            outcome
                        };
                    }
                    BodyInput::Frame(Ok(_)) => {
                        return fail_body(
                            connection,
                            body,
                            MiddlewareError::InvalidState,
                            &request_id,
                        )
                        .await;
                    }
                    BodyInput::Frame(Err(error)) => {
                        return fail_body(connection, body, error, &request_id).await;
                    }
                    BodyInput::Disconnect => {
                        detach_body(body);
                        return ForwardOutcome::Disconnect;
                    }
                }
            }
        };
        let terminal = frame.terminal();
        let Ok(message) = Utf8Bytes::try_from(frame.into_bytes()) else {
            return fail_body(connection, body, MiddlewareError::InvalidState, &request_id).await;
        };
        let phase = match (first_frame_written, terminal) {
            (false, true) => FramePhase::FirstAndTerminal,
            (false, false) => FramePhase::First,
            (true, true) => FramePhase::Terminal,
            (true, false) => FramePhase::Data,
        };
        // 仅 created 需要核对中断目标，保留独立的重复字段检查
        let created_id = if delivery.check_created_id {
            super::interrupt::ResponseInterrupt::created_id(&message)
        } else {
            None
        };
        let Ok(write) = connection
            .send_text(
                message,
                WriteContext::request(&request_id, phase).with_error_code(delivery.error_code),
            )
            .await
        else {
            detach_body(body);
            return ForwardOutcome::Disconnect;
        };
        if write == WriteOutcome::Written {
            first_frame_written = true;
            if let Some(id) = created_id {
                interrupt.observe_created(id, response_control);
                if forward_interrupt(connection, &mut interrupt, response_control, &request_id)
                    .await
                    == ForwardOutcome::Disconnect
                {
                    detach_body(body);
                    return ForwardOutcome::Disconnect;
                }
            }
        }
        terminal_write = terminal.then_some(write);
    }
}

fn detach_body(body: Box<dyn MiddlewareBody>) {
    // 客户端已离线时不能让连接 handler 等待可能仍在结算的请求；close future
    // 继续持有唯一正文和执行守卫，保证已启动的费用与租约清理不会被取消
    drop(tokio::spawn(body.close()));
}

fn validate_frame(
    frame: &MiddlewareFrame,
    validator: &mut ResponsesDeliveryValidator,
    facts: &ResponseValidationFacts,
) -> Result<WebSocketDelivery, MiddlewareError> {
    if !matches!(
        frame.framing(),
        MiddlewareFraming::JsonDocument | MiddlewareFraming::RawBytes
    ) || std::str::from_utf8(frame.bytes()).is_err()
    {
        return Err(MiddlewareError::InvalidState);
    }
    validator
        .validate_websocket_frame(frame.bytes(), frame.transformed(), facts)
        .map_err(|_| MiddlewareError::InvalidState)
}

enum BodyInput {
    Frame(Result<Option<MiddlewareFrame>, MiddlewareError>),
    Disconnect,
}

async fn next_body_input(
    connection: &mut ResponsesWebSocketConnection,
    body: &mut dyn MiddlewareBody,
    response_control: &ResponseControl,
    interrupt: &mut super::interrupt::ResponseInterrupt,
    request_id: &Arc<str>,
    terminal_seen: bool,
    reconnect_after_terminal: &mut bool,
) -> BodyInput {
    // 处理控制帧时继续持有同一个读取 future，不能取消正在加工正文的中间件
    let frame = body.next_frame();
    tokio::pin!(frame);
    loop {
        tokio::select! {
            event = connection.next_active_event() => {
                let Some(event) = event else { return BodyInput::Disconnect; };
                match &event.event {
                    ConnectionEvent::Text(payload) => {
                        if is_response_create(payload) {
                            connection.defer(event);
                            continue;
                        }
                        if !terminal_seen && interrupt.retain(payload) {
                            if forward_interrupt(connection, interrupt, response_control, request_id).await == ForwardOutcome::Disconnect {
                                return BodyInput::Disconnect;
                            }
                            continue;
                        }
                        if send_control(connection, response_control, payload, request_id).await == ForwardOutcome::Disconnect {
                            return BodyInput::Disconnect;
                        }
                    }
                    ConnectionEvent::Expired => {
                        // 允许当前响应收尾，外层仍会在下一轮准入前关闭过期连接
                    }
                    ConnectionEvent::Binary => {
                        connection.defer(event);
                    }
                    ConnectionEvent::Exited(_) => return BodyInput::Disconnect,
                }
            }
            event = response_control.receive(), if terminal_seen => {
                match forward_control_event(connection, response_control, event).await {
                    ForwardOutcome::Disconnect => return BodyInput::Disconnect,
                    // 终态写出后仍需完成结算，失效通知留到响应收尾后再触发空闲关闭
                    ForwardOutcome::ReconnectIfIdle => *reconnect_after_terminal = true,
                    ForwardOutcome::Continue => {}
                }
            }
            frame = &mut frame => return BodyInput::Frame(frame),
        }
    }
}

async fn fail_body(
    connection: &mut ResponsesWebSocketConnection,
    mut body: Box<dyn MiddlewareBody>,
    error: MiddlewareError,
    request_id: &Arc<str>,
) -> ForwardOutcome {
    let gateway = middleware_gateway_error(error);
    let _ = body
        .record_client_status(gateway_error_contract(gateway.kind()).0.as_u16())
        .await;
    body.close().await;
    send_gateway_error(connection, &gateway, request_id).await
}

fn middleware_gateway_error(error: MiddlewareError) -> GatewayError {
    match error {
        MiddlewareError::Gateway(error) => error,
        MiddlewareError::Engine(error) => gateway_error_from_engine(&error),
        MiddlewareError::Provider(error) => GatewayError::from_provider(&error),
        MiddlewareError::Rejected | MiddlewareError::Remote { rejected: true, .. } => {
            GatewayError::new(
                GatewayErrorKind::PolicyDenied,
                "Request middleware rejected the request.",
            )
        }
        MiddlewareError::Fault | MiddlewareError::Remote { .. } | MiddlewareError::InvalidState => {
            GatewayError::new(
                GatewayErrorKind::Internal,
                "Request middleware returned an invalid response.",
            )
        }
    }
}

fn middleware_error_status(error: &MiddlewareError) -> u16 {
    match error {
        MiddlewareError::Gateway(error) => gateway_error_contract(error.kind()).0.as_u16(),
        MiddlewareError::Engine(error) => {
            gateway_error_contract(gateway_error_from_engine(error).kind())
                .0
                .as_u16()
        }
        MiddlewareError::Provider(error) => {
            gateway_error_contract(GatewayError::from_provider(error).kind())
                .0
                .as_u16()
        }
        MiddlewareError::Rejected | MiddlewareError::Remote { rejected: true, .. } => {
            StatusCode::FORBIDDEN.as_u16()
        }
        MiddlewareError::Fault | MiddlewareError::Remote { .. } | MiddlewareError::InvalidState => {
            StatusCode::INTERNAL_SERVER_ERROR.as_u16()
        }
    }
}

pub(super) async fn send_middleware_error(
    connection: &mut ResponsesWebSocketConnection,
    error: MiddlewareError,
    request_id: &Arc<str>,
) -> ForwardOutcome {
    send_gateway_error(connection, &middleware_gateway_error(error), request_id).await
}

struct WebSocketExecutionBody {
    execution: PendingExecution,
    encoder: OpenAiResponsesEncoder,
    validation: ResponseValidationFacts,
    pending: VecDeque<MiddlewareFrame>,
    pending_replay: ReplayCapture,
    request_id: Arc<str>,
    capture: ReplayCaptureHandle,
    delivery: StreamDelivery,
    transformed_pending: bool,
    awaiting_terminal_eof: bool,
    finished: bool,
}

impl WebSocketExecutionBody {
    fn new(
        session: Box<dyn ExecutionSession>,
        request_id: Arc<str>,
        capture: ReplayCaptureHandle,
        validation: ResponseValidationFacts,
    ) -> Self {
        Self {
            execution: PendingExecution::new(session),
            encoder: OpenAiResponsesEncoder::new(),
            validation,
            pending: VecDeque::new(),
            pending_replay: ReplayCapture::default(),
            request_id,
            capture,
            delivery: StreamDelivery::Ready,
            transformed_pending: false,
            awaiting_terminal_eof: false,
            finished: false,
        }
    }

    async fn prime(&mut self) -> Result<(), MiddlewareError> {
        self.fill_pending().await?;
        if self.pending.is_empty() {
            return Err(MiddlewareError::InvalidState);
        }
        Ok(())
    }

    fn response_headers(&mut self) -> &[ProviderResponseHeader] {
        self.execution
            .session_mut()
            .map_or(&[], |session| session.response_headers())
    }

    async fn fill_pending(&mut self) -> Result<(), MiddlewareError> {
        while self.pending.is_empty() && !self.finished {
            if self.awaiting_terminal_eof {
                if !self.delivery.is_committed() {
                    return Err(MiddlewareError::InvalidState);
                }
                let result = self
                    .execution
                    .session_mut()
                    .ok_or(MiddlewareError::InvalidState)?
                    .next_event()
                    .await;
                match result {
                    Ok(None) if self.execution.is_finalized() => {
                        let mut capture = self
                            .capture
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        self.pending_replay.response_id =
                            self.encoder.response_id().map(str::to_owned);
                        *capture = std::mem::take(&mut self.pending_replay);
                        drop(capture);
                        self.execution.disarm();
                        self.finished = true;
                        continue;
                    }
                    Err(_) if self.encoder.has_wire_failure() && self.execution.is_finalized() => {
                        self.execution.disarm();
                        self.finished = true;
                        continue;
                    }
                    Ok(None | Some(_)) => return Err(MiddlewareError::InvalidState),
                    Err(error) => return Err(MiddlewareError::Engine(error)),
                }
            }
            let session = self
                .execution
                .session_mut()
                .ok_or(MiddlewareError::InvalidState)?;
            let delivery = match self.delivery.next_batch(session).await {
                Ok(Some(delivery)) => delivery,
                Ok(None) => return Err(MiddlewareError::InvalidState),
                Err(MiddlewareError::Engine(error)) if self.delivery.is_committed() => {
                    self.push_gateway_error(
                        gateway_error_from_engine(&error),
                        crate::data_plane::error::upstream_retry_headers(&error),
                    );
                    continue;
                }
                Err(error) => return Err(error),
            };
            let mut messages = Vec::new();
            for mut event in delivery.into_provider_events() {
                self.validation.observe_event(&event);
                let transformed = self.transformed_pending || event.middleware_transformed();
                if let Some(update) = event.take_session_update() {
                    self.pending_replay.provider_state = Some(update);
                }
                self.pending_replay.reconnect_websocket |= event.prefers_websocket_reconnect();
                let encoded = self.encoder.push_websocket(&event);
                if encoded.is_empty() {
                    self.transformed_pending = transformed;
                    continue;
                }
                let framing = if event.wire_event().is_some_and(|wire| {
                    wire.raw_websocket_message().is_some() && !wire.has_json_data()
                }) {
                    MiddlewareFraming::RawBytes
                } else {
                    MiddlewareFraming::JsonDocument
                };
                messages.extend(
                    encoded
                        .into_iter()
                        .map(|message| (message, transformed, framing)),
                );
                self.transformed_pending = false;
            }
            let terminal = self.encoder.is_completed() || self.encoder.has_wire_failure();
            let last = messages.len().saturating_sub(1);
            self.pending.extend(messages.into_iter().enumerate().map(
                |(index, (message, transformed, framing))| {
                    MiddlewareFrame::new(Bytes::from(message), framing, terminal && index == last)
                        .with_transformed(transformed)
                },
            ));
            self.awaiting_terminal_eof = terminal;
            if self.pending.is_empty() {
                if terminal {
                    return Err(MiddlewareError::InvalidState);
                }
                continue;
            }
        }
        Ok(())
    }

    fn push_gateway_error(
        &mut self,
        error: GatewayError,
        headers: serde_json::Map<String, serde_json::Value>,
    ) {
        let (status, default_type, default_code) = gateway_error_contract(error.kind());
        self.pending.push_back(MiddlewareFrame::new(
            Bytes::from(
                error_event(
                    status,
                    error.client_error_type().unwrap_or(default_type),
                    error.client_error_code().unwrap_or(default_code),
                    error.client_message(),
                    None,
                    Some(&self.request_id),
                    headers,
                )
                .to_string(),
            ),
            MiddlewareFraming::JsonDocument,
            true,
        ));
        self.finished = true;
    }
}

impl MiddlewareBody for WebSocketExecutionBody {
    fn disable_prelude_replay(&mut self) {
        if let Some(session) = self.execution.session_mut() {
            session.disable_prelude_replay();
        }
    }

    fn next_frame(&mut self) -> BoxFuture<'_, Result<Option<MiddlewareFrame>, MiddlewareError>> {
        Box::pin(async move {
            if let Some(frame) = self.pending.pop_front() {
                return Ok(Some(frame));
            }
            if self.finished {
                return Ok(None);
            }
            self.fill_pending().await?;
            Ok(self.pending.pop_front())
        })
    }

    fn commit_downstream(
        &mut self,
        status: Option<u16>,
    ) -> BoxFuture<'_, Result<(), MiddlewareError>> {
        Box::pin(async move {
            self.delivery
                .commit_downstream(self.execution.session_mut(), status)
                .await?;
            Ok(())
        })
    }

    fn record_client_status(&mut self, status: u16) -> BoxFuture<'_, Result<(), MiddlewareError>> {
        Box::pin(async move {
            let Some(session) = self.execution.session_mut() else {
                return Ok(());
            };
            session
                .record_client_status(status)
                .await
                .map_err(MiddlewareError::Engine)
        })
    }

    fn is_finalized(&self) -> bool {
        self.execution.is_finalized()
    }

    fn close(mut self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async move { self.execution.cancel_and_finalize().await })
    }
}

pub(super) async fn send_gateway_error(
    connection: &mut ResponsesWebSocketConnection,
    error: &GatewayError,
    request_id: &Arc<str>,
) -> ForwardOutcome {
    let (status, default_type, default_code) = gateway_error_contract(error.kind());
    let mut headers = serde_json::Map::new();
    if let Some(seconds) = crate::client_error::retry_after_seconds(error) {
        headers.insert("retry-after".to_owned(), seconds.to_string().into());
    }
    let event = error_event(
        status,
        error.client_error_type().unwrap_or(default_type),
        error.client_error_code().unwrap_or(default_code),
        error.client_message(),
        error.client_error_parameter(),
        Some(request_id),
        headers,
    );
    send_request_error(connection, event, request_id).await
}

pub(super) async fn send_protocol_error(
    connection: &mut ResponsesWebSocketConnection,
    status: StatusCode,
    body: ProtocolErrorBody,
    request_id: &Arc<str>,
) -> ForwardOutcome {
    let error = body.error;
    let event = error_event(
        status,
        error.kind,
        error.code,
        &error.message,
        error.param.as_deref(),
        Some(request_id),
        serde_json::Map::new(),
    );
    send_request_error(connection, event, request_id).await
}

async fn send_request_error(
    connection: &mut ResponsesWebSocketConnection,
    event: serde_json::Value,
    request_id: &Arc<str>,
) -> ForwardOutcome {
    if send_error_event(
        connection,
        event,
        WriteContext::request(request_id, FramePhase::Error),
    )
    .await
    {
        ForwardOutcome::Continue
    } else {
        ForwardOutcome::Disconnect
    }
}

pub(super) async fn send_error_event(
    connection: &mut ResponsesWebSocketConnection,
    event: serde_json::Value,
    context: WriteContext,
) -> bool {
    let context = context.with_error_code(response_error_code(&event));
    connection
        .send_text(event.to_string(), context)
        .await
        .is_ok()
}

async fn send_metadata(
    connection: &mut ResponsesWebSocketConnection,
    request_id: &Arc<str>,
    message: String,
) -> bool {
    connection
        .send_text(
            message,
            WriteContext::request(request_id, FramePhase::Metadata),
        )
        .await
        .is_ok()
}

async fn forward_interrupt(
    connection: &mut ResponsesWebSocketConnection,
    interrupt: &mut super::interrupt::ResponseInterrupt,
    control: &ResponseControl,
    request_id: &Arc<str>,
) -> ForwardOutcome {
    let reply = tokio::select! {
        _ = connection.wait_for_exit() => return ForwardOutcome::Disconnect,
        reply = interrupt.forward_pending(control) => reply,
    };
    match reply {
        Some(message) => send_interrupt_failure(connection, message, request_id).await,
        None => ForwardOutcome::Continue,
    }
}

async fn send_interrupt_failure(
    connection: &mut ResponsesWebSocketConnection,
    message: String,
    request_id: &Arc<str>,
) -> ForwardOutcome {
    if connection
        .send_text(message, WriteContext::request(request_id, FramePhase::Data))
        .await
        .is_ok()
    {
        ForwardOutcome::Continue
    } else {
        ForwardOutcome::Disconnect
    }
}

pub(super) async fn send_control(
    connection: &mut ResponsesWebSocketConnection,
    control: &ResponseControl,
    payload: &str,
    request_id: &Arc<str>,
) -> ForwardOutcome {
    // HTTP 桥接没有原连接可中断；普通 error 会使 Codex 丢弃仍可正常完成的响应流
    // 仅在发送前确认无绑定时拒绝中断，不把发送结果不明的失败伪装成明确拒绝
    if control.binding().is_none()
        && let Some(message) = super::interrupt::ResponseInterrupt::unavailable_event(payload)
    {
        return send_interrupt_failure(connection, message, request_id).await;
    }
    let result = tokio::select! {
        _ = connection.wait_for_exit() => return ForwardOutcome::Disconnect,
        result = control.send(payload) => result,
    };
    if result.is_err() {
        return send_gateway_error(
            connection,
            &GatewayError::new(
                GatewayErrorKind::InvalidRequest,
                "No upstream WebSocket connection is available for control messages.",
            ),
            request_id,
        )
        .await;
    }
    ForwardOutcome::Continue
}

pub(super) async fn forward_control_event(
    connection: &mut ResponsesWebSocketConnection,
    control: &ResponseControl,
    event: Result<String, ResponseControlUnavailable>,
) -> ForwardOutcome {
    let Ok(payload) = event else {
        control.clear();
        return ForwardOutcome::ReconnectIfIdle;
    };
    let mut context = WriteContext::connection(FramePhase::Data);
    if connection.has_websocket_middleware {
        context = context.with_error_code(websocket_control_error_code(&payload));
    }
    if connection.send_text(payload, context).await.is_err() {
        return ForwardOutcome::Disconnect;
    }
    ForwardOutcome::Continue
}
