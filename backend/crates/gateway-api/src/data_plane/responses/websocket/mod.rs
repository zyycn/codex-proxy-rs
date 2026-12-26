//! OpenAI Responses WebSocket 的升级、连接与串行 session 编排

pub mod connection;
mod forward;
mod interrupt;
mod protocol;

use crate::request_context::request_client_context;
use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
};

use axum::{
    extract::{Extension, State, connect_info::ConnectInfo},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use bytes::Bytes;
use gateway_core::{
    diagnostics::{TraceContext, diagnostic_json},
    engine::{
        execution::{AuthenticatedClient, ClientTransport},
        middleware::{FrozenMiddlewarePlan, MiddlewareError},
        response_control::ResponseControl,
    },
    lifecycle::{ConnectionGuard, ConnectionLifecycle},
    operation::OperationKind,
};
use gateway_protocol::openai::OPENAI_PROTOCOL;

use crate::middleware::headers::encode_headers;
use crate::{
    ApiState,
    data_plane::middleware::{RequestInput, invoke_request, request_parts},
    data_plane::{
        auth::{
            ClientKeyHeaders, authenticate_client, client_access_error_response, provider_denial,
        },
        error::runtime_unavailable_response,
        service::DataPlaneService,
    },
};

use super::{request::OpenAiRequestHeaders, validation::ResponseValidationFacts};
use connection::{
    ConnectionEvent, FramePhase, ResponsesWebSocketConnection, Socket, Upgrade, WriteContext,
};
use forward::{
    ConnectionReplaySnapshot, ForwardOutcome, execution_response, forward_control_event,
    forward_response, new_replay_capture, send_control, send_gateway_error, send_middleware_error,
    send_protocol_error,
};
pub use protocol::{ResponseCreateFrameError, decode_response_create_with_context};
use protocol::{connection_limit_event, is_response_create};

const TEXT_FRAMES_ONLY: &str = "Responses WebSocket accepts text frames only.";
const CONNECTION_LIMIT_CLOSE_REASON: &str = "Responses websocket connection limit reached";

/// 将已认证的 `GET /v1/responses` 升级为 Responses WebSocket
pub(crate) async fn responses_websocket(
    State(state): State<ApiState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    middleware: Option<Extension<FrozenMiddlewarePlan>>,
    lifetime: Option<Extension<Arc<crate::middleware::CallLifetime>>>,
    headers: HeaderMap,
    websocket: Upgrade,
) -> Response {
    let service = state.data_plane().clone();
    let client = match authenticate_client(&service, &headers, ClientKeyHeaders::Bearer).await {
        Ok(client) => client,
        Err(error) => return client_access_error_response(error),
    };
    let (client_ip, user_agent) = request_client_context(
        &headers,
        connect_info.map(|Extension(ConnectInfo(address))| address),
    );
    ResponsesWebSocketAdapter::new(service).upgrade_with_client_context(
        websocket,
        client,
        client_ip,
        user_agent,
        headers,
        middleware.map(|Extension(plan)| plan),
        lifetime.map(|Extension(lifetime)| lifetime),
    )
}

/// 已鉴权 Responses WebSocket 升级边界
#[derive(Clone)]
pub(crate) struct ResponsesWebSocketAdapter {
    service: DataPlaneService,
}

impl ResponsesWebSocketAdapter {
    /// 绑定应用提供的唯一 OpenAI 客户端服务端口
    #[must_use]
    pub const fn new(service: DataPlaneService) -> Self {
        Self { service }
    }

    #[expect(clippy::too_many_arguments)]
    fn upgrade_with_client_context(
        &self,
        websocket: Upgrade,
        client: AuthenticatedClient,
        client_ip: Option<IpAddr>,
        user_agent: Option<String>,
        raw_headers: HeaderMap,
        middleware: Option<FrozenMiddlewarePlan>,
        lifetime: Option<Arc<crate::middleware::CallLifetime>>,
    ) -> Response {
        let connection_guard = match self.service.try_register_connection() {
            Ok(guard) => guard,
            Err(_) => return runtime_unavailable_response().into_response(),
        };
        let connection_id = self.service.next_request_id().replacen("req_", "ws_", 1);
        TraceContext::new(&connection_id).headers(
            "client.connection.headers",
            serde_json::json!({"transport": "websocket", "method": "GET", "path": crate::data_plane::router::RESPONSES_PATH}),
            raw_headers
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_bytes())),
        );
        let session = ResponsesWebSocketSession {
            service: self.service.clone(),
            client,
            connection_id,
            client_ip,
            user_agent,
            raw_headers,
            lifecycle: self.service.lifecycle(),
            connection_guard,
            middleware,
        };
        let origin = crate::middleware::current();
        websocket.on_upgrade(move |socket| async move {
            let _lifetime = lifetime;
            crate::middleware::scope(origin, serve_responses_websocket(socket, session)).await;
        })
    }
}

struct ResponsesWebSocketSession {
    service: DataPlaneService,
    client: AuthenticatedClient,
    connection_id: String,
    client_ip: Option<IpAddr>,
    user_agent: Option<String>,
    raw_headers: HeaderMap,
    lifecycle: Arc<dyn ConnectionLifecycle>,
    connection_guard: Box<dyn ConnectionGuard>,
    middleware: Option<FrozenMiddlewarePlan>,
}

async fn serve_responses_websocket(socket: Socket, session: ResponsesWebSocketSession) {
    let ResponsesWebSocketSession {
        service,
        client,
        connection_id,
        client_ip,
        user_agent,
        mut raw_headers,
        lifecycle,
        connection_guard,
        middleware,
    } = session;
    tracing::info!(
        websocket_connection_id = %connection_id,
        "Responses WebSocket connected"
    );
    let _connection_guard = connection_guard;
    let cancellation = lifecycle.cancellation().child_token();
    let _connection_cancellation =
        crate::middleware::websocket::CancelOnDrop(Some(cancellation.clone()));
    let mut connection = ResponsesWebSocketConnection::new(
        socket,
        connection_id,
        cancellation.clone(),
        middleware,
        encode_headers(&raw_headers).into(),
    );
    // 帧中间件可能改写终态，此时不能据原始响应关闭下游连接
    let reconnect_for_replay = !connection.has_websocket_middleware;
    let mut request_count = 0_u64;
    let mut replay = ConnectionReplaySnapshot::default();
    let mut response_control = ResponseControl::default();
    let draining = lifecycle.draining();

    loop {
        if draining.is_cancelled() {
            connection.close_for_drain().await;
            break;
        }
        let event = tokio::select! {
            () = draining.cancelled() => continue,
            event = connection.next_event() => {
                if draining.is_cancelled() {
                    continue;
                }
                let Some(event) = event else { break };
                event
            }
            event = response_control.receive() => {
                let outcome = forward_control_event(&mut connection, &response_control, event).await;
                if disconnect_after_forward(&mut connection, outcome, reconnect_for_replay).await {
                    break;
                }
                continue;
            }
        };
        let payload = match event {
            ConnectionEvent::Text(payload) => payload,
            ConnectionEvent::Binary => {
                connection.close_policy(TEXT_FRAMES_ONLY).await;
                break;
            }
            ConnectionEvent::Expired => {
                expire_connection(&mut connection).await;
                break;
            }
            ConnectionEvent::Exited(_) => break,
        };
        if connection.is_expired() {
            expire_connection(&mut connection).await;
            break;
        }
        let correlation_id = Arc::<str>::from(service.next_request_id());
        let create = protocol::parse_create_body(&payload);
        // 无法构造完整对象时保留原有的轻量分类，避免把创建帧误当成控制消息
        if matches!(create, Err(ResponseCreateFrameError::UnsupportedType))
            || (create.is_err() && !is_response_create(&payload))
        {
            if send_control(
                &mut connection,
                &response_control,
                &payload,
                &correlation_id,
            )
            .await
                == ForwardOutcome::Disconnect
            {
                break;
            }
            continue;
        }
        request_count = request_count.saturating_add(1);
        let original_headers = raw_headers.clone();
        let request_headers = OpenAiRequestHeaders::from_headers(&original_headers)
            .with_downstream_websocket_connection_id(connection.id().to_owned());
        let decoded = match create
            .and_then(|body| protocol::decode_response_create_body(body, &request_headers))
        {
            Ok(decoded) => decoded,
            Err(error) => {
                trace_rejected_request(
                    &correlation_id,
                    connection.id(),
                    &payload,
                    "decode",
                    &error.to_string(),
                );
                if send_protocol_error(
                    &mut connection,
                    StatusCode::BAD_REQUEST,
                    error.protocol_body(),
                    &correlation_id,
                )
                .await
                    == ForwardOutcome::Disconnect
                {
                    break;
                }
                continue;
            }
        };
        // deadline 与 Text 可能同时就绪；在任何上游执行开始前再次封住该竞争窗口
        if connection.is_expired() {
            trace_rejected_request(
                &correlation_id,
                connection.id(),
                &payload,
                "connection_expired",
                "",
            );
            expire_connection(&mut connection).await;
            break;
        }
        response_control.clear();
        let execution = service.execution();
        let preparation = async {
            // 握手的显式改写可继承，Key 策略与宿主设置仍在每轮执行前刷新
            let mut client = client.clone();
            execution.confirm_configuration().await?;
            let current = execution.request_settings();
            if let Some(settings) = client.request_settings().or(current.as_ref()) {
                let current = current.as_ref().ok_or_else(|| {
                    gateway_core::error::GatewayError::new(
                        gateway_core::error::GatewayErrorKind::Internal,
                        "Gateway configuration is unavailable.",
                    )
                })?;
                let rebased = settings.rebase(current.snapshot()).map_err(|_| {
                    gateway_core::error::GatewayError::new(
                        gateway_core::error::GatewayErrorKind::InvalidRequest,
                        "Request settings are invalid.",
                    )
                })?;
                let snapshot = rebased.snapshot();
                if !Arc::ptr_eq(client.snapshot(), &snapshot) {
                    client =
                        client.with_provider_denial(provider_denial(&snapshot, &original_headers)?);
                }
                client = client.with_request_settings(rebased);
            }
            execution.prepare_execution(client).await
        };
        let prepared = match tokio::select! {
            biased;
            _ = connection.wait_for_exit() => break,
            prepared = preparation => prepared,
        } {
            Ok(prepared) => prepared,
            Err(error) => {
                trace_rejected_request(
                    &correlation_id,
                    connection.id(),
                    &payload,
                    "start",
                    &error.to_string(),
                );
                if send_gateway_error(&mut connection, &error, &correlation_id).await
                    == ForwardOutcome::Disconnect
                {
                    break;
                }
                continue;
            }
        };
        let prepared = prepared.with_connection_cancellation(cancellation.clone());
        let request_id = Arc::<str>::from(prepared.request_id().to_string());
        response_control = prepared.response_control();
        let capture = new_replay_capture();
        let validation = ResponseValidationFacts::default();
        let original_body = Bytes::from(payload);
        let input = RequestInput {
            endpoint: crate::data_plane::router::RESPONSES_PATH.to_owned(),
            protocol: OPENAI_PROTOCOL.to_owned(),
            operation: Some(OperationKind::Generate),
            transport: ClientTransport::WebSocket,
            model_hint: Some(decoded.metadata().requested_model().to_owned()),
            headers: encode_headers(&raw_headers),
            body: original_body.clone(),
        };
        // 握手的轮次头只属于首次执行，复用连接时由各 response.create 携带本轮数据
        raw_headers.remove("x-codex-turn-state");
        raw_headers.remove("x-codex-turn-metadata");
        raw_headers.remove("x-codex-guardian");
        if raw_headers
            .get("x-openai-subagent")
            .is_some_and(|value| value == "guardian")
        {
            raw_headers.remove("x-openai-subagent");
        }
        let service_for_terminal = service.clone();
        let replay_for_terminal = replay.clone();
        let connection_id_for_terminal = connection.id().to_owned();
        let user_agent_for_terminal = user_agent.clone();
        let request_id_for_terminal = Arc::clone(&request_id);
        let capture_for_terminal = Arc::clone(&capture);
        let validation_for_terminal = validation.clone();
        let invoke = invoke_request(
            execution,
            prepared,
            input,
            Box::new(move |prepared, request| {
                Box::pin(async move {
                    let (protocol, headers, body) = request_parts(request.clone())?;
                    if protocol != OPENAI_PROTOCOL {
                        return Err(MiddlewareError::Rejected);
                    }
                    // 帧正文或本轮请求头变化时重新解释，不能复用改写前的路由与续接事实
                    let decoded = if body == original_body && headers == original_headers {
                        decoded
                    } else {
                        drop(decoded);
                        let payload =
                            std::str::from_utf8(&body).map_err(|_| MiddlewareError::Rejected)?;
                        let request_headers = OpenAiRequestHeaders::from_headers(&headers)
                            .with_downstream_websocket_connection_id(
                                connection_id_for_terminal.clone(),
                            );
                        decode_response_create_with_context(payload, &request_headers)
                            .map_err(|_| MiddlewareError::Rejected)?
                    }
                    .with_client_context(client_ip, user_agent_for_terminal);
                    drop(original_body);
                    let decoded = replay_for_terminal
                        .prepare(decoded)
                        .with_middleware_capabilities(&request)?;
                    let started = service_for_terminal
                        .start_prepared_generation(
                            prepared,
                            decoded,
                            ClientTransport::WebSocket,
                            crate::data_plane::router::RESPONSES_PATH,
                        )
                        .await
                        .map_err(MiddlewareError::Gateway)?;
                    started.session.trace().record(
                        "client.connection",
                        serde_json::json!({
                            "transport": "websocket",
                            "connectionId": connection_id_for_terminal,
                            "correlationId": request_id_for_terminal.as_ref(),
                            "requestIndex": request_count,
                        }),
                    );
                    started
                        .session
                        .trace()
                        .capture_request("client.request.body", &body);
                    execution_response(started, capture_for_terminal, validation_for_terminal).await
                })
            }),
        );
        let response = tokio::select! {
            biased;
            _ = connection.wait_for_exit() => break,
            response = invoke => response,
        };
        let response = match response {
            Ok(response) => response,
            Err(error) => {
                if send_middleware_error(&mut connection, error, &request_id).await
                    == ForwardOutcome::Disconnect
                {
                    break;
                }
                continue;
            }
        };
        let outcome = forward_response(
            &mut connection,
            response,
            request_id,
            &mut replay,
            capture,
            validation,
            &response_control,
        )
        .await;
        if disconnect_after_forward(&mut connection, outcome, reconnect_for_replay).await {
            break;
        }
        if connection.is_expired() {
            expire_connection(&mut connection).await;
            break;
        }
    }

    connection.log_summary(request_count);
}

async fn disconnect_after_forward(
    connection: &mut ResponsesWebSocketConnection,
    outcome: ForwardOutcome,
    reconnect_for_replay: bool,
) -> bool {
    outcome == ForwardOutcome::Disconnect
        || (outcome == ForwardOutcome::ReconnectIfIdle
            && reconnect_for_replay
            && !connection.is_expired()
            && connection.close_for_replay_if_idle().await)
}

// 尚未建立模型请求的拒绝也保留原文入口，用返回给客户端的 correlation ID 检索
fn trace_rejected_request(
    correlation_id: &str,
    connection_id: &str,
    payload: &str,
    phase: &'static str,
    error: &str,
) {
    let trace = TraceContext::new(correlation_id);
    trace.record(
        "client.connection",
        serde_json::json!({"connectionId": connection_id}),
    );
    trace.capture_request("client.request.body", payload.as_bytes());
    trace.record(
        "client.request.rejected",
        serde_json::json!({
            "phase": phase, "detail": diagnostic_json(&serde_json::json!({"message": error})),
        }),
    );
}

async fn expire_connection(connection: &mut ResponsesWebSocketConnection) {
    if forward::send_error_event(
        connection,
        connection_limit_event(),
        WriteContext::connection(FramePhase::ConnectionLimit),
    )
    .await
    {
        connection
            .close_for_connection_limit(CONNECTION_LIMIT_CLOSE_REASON)
            .await;
    }
}
