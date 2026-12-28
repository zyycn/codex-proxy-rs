//! OpenAI Provider 原生端点的请求与响应交付边界

use std::{
    future::Future,
    net::IpAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use axum::{
    body::{Body, Bytes},
    http::{HeaderMap, HeaderValue, StatusCode, header::CONTENT_TYPE},
    response::{IntoResponse, Response},
};
use gateway_core::{
    engine::{
        execution::{
            AuthenticatedClient, ClientTransport, ExecutionRequestMetadata, ExecutionSession,
            PreparedRootExecution, StartedExecution,
        },
        middleware::{MiddlewareError, MiddlewareFrame, MiddlewareFraming, MiddlewareResponse},
    },
    error::GatewayError,
    operation::Operation,
    routing::UpstreamModelId,
};
use gateway_protocol::openai::OPENAI_PROTOCOL;

use crate::client_error::{ProtocolError, ProtocolErrorBody};
use crate::data_plane::middleware::{
    ExpectedBody, PendingExecution, RequestInput, buffered_response, error_response,
    into_http_response, invoke_request, pending_execution_response, request_parts,
};
use crate::middleware::headers::encode_headers;
use gateway_core::event::ProviderEvent;

use crate::data_plane::{
    error::{engine_error_response, gateway_error_response, protocol_error_response},
    headers::forwardable_response_headers,
    service::DataPlaneService,
};

impl DataPlaneService {
    pub(super) async fn start_openai_endpoint(
        &self,
        prepared: PreparedRootExecution,
        operation: gateway_core::operation::Operation,
        upstream_model: Option<UpstreamModelId>,
        (client_ip, user_agent): (Option<IpAddr>, Option<String>),
        endpoint: String,
        transport: ClientTransport,
    ) -> Result<StartedExecution, GatewayError> {
        let provider = super::provider_kind()?;
        self.execution()
            .start_prepared_provider_endpoint(
                prepared,
                provider,
                upstream_model,
                operation,
                ExecutionRequestMetadata {
                    protocol: OPENAI_PROTOCOL.to_owned(),
                    endpoint,
                    transport,
                    stream: transport == ClientTransport::HttpSse,
                    client_ip,
                    user_agent,
                    previous_response_id: None,
                },
            )
            .await
    }
}

/// Provider 自有端点也先冻结身份，再通过统一请求链进入原有执行与结算路径
pub(super) async fn provider_endpoint_response<F, Fut>(
    service: DataPlaneService,
    client: AuthenticatedClient,
    input: RequestInput,
    client_ip: Option<IpAddr>,
    user_agent: Option<String>,
    decode: F,
) -> Response
where
    F: FnOnce(Bytes, HeaderMap) -> Fut + Send + 'static,
    Fut: Future<Output = Result<Operation, GatewayError>> + Send,
{
    let execution = service.execution();
    let prepared = match execution.prepare_execution(client).await {
        Ok(prepared) => prepared,
        Err(error) => return gateway_error_response(&error),
    };
    prepared_endpoint_response(service, prepared, input, client_ip, user_agent, decode).await
}

pub(super) async fn prepared_endpoint_response<F, Fut>(
    service: DataPlaneService,
    prepared: PreparedRootExecution,
    input: RequestInput,
    client_ip: Option<IpAddr>,
    user_agent: Option<String>,
    decode: F,
) -> Response
where
    F: FnOnce(Bytes, HeaderMap) -> Fut + Send + 'static,
    Fut: Future<Output = Result<Operation, GatewayError>> + Send,
{
    let execution = service.execution();
    let request_id = prepared.request_id().clone();
    let endpoint = input.endpoint.clone();
    let passthrough = endpoint == super::TRANSCRIPTIONS_PATH;
    let transport = input.transport;
    let execution_entered = Arc::new(AtomicBool::new(false));
    let terminal_entered = Arc::clone(&execution_entered);
    let result = invoke_request(
        execution,
        prepared,
        input,
        Box::new(move |prepared, request| {
            Box::pin(async move {
                let (protocol, headers, body) = request_parts(request.clone())?;
                if protocol != OPENAI_PROTOCOL {
                    return Err(MiddlewareError::Rejected);
                }
                let operation = request.apply_capabilities(decode(body, headers).await?)?;
                terminal_entered.store(true, Ordering::Relaxed);
                let started = match service
                    .start_openai_endpoint(
                        prepared,
                        operation,
                        // 原生端点的模型语义由 Provider 从正文提取并检查账号政策
                        None,
                        (client_ip, user_agent),
                        endpoint,
                        transport,
                    )
                    .await
                {
                    Ok(started) => started,
                    Err(error) => {
                        return buffered_response(OPENAI_PROTOCOL, gateway_error_response(&error))
                            .await;
                    }
                };
                if started.stream {
                    super::images::image_stream_response(started).await
                } else {
                    collect_endpoint_response(started, passthrough).await
                }
            })
        }),
    )
    .await;
    let response = match result {
        Ok(response) => {
            let expected = if transport == ClientTransport::HttpSse
                && response.headers().iter().any(|header| {
                    header.name().eq_ignore_ascii_case("content-type")
                        && std::str::from_utf8(header.value())
                            .is_ok_and(gateway_protocol::http::is_event_stream)
                }) {
                ExpectedBody::Sse { keep_alive: false }
            } else if passthrough {
                ExpectedBody::SinglePayload
            } else {
                ExpectedBody::SingleJson
            };
            into_http_response(response, expected, OPENAI_PROTOCOL).await
        }
        Err(error) => error_response(error),
    };
    if !execution_entered.load(Ordering::Relaxed) {
        return response;
    }
    let mut response = if response.headers().contains_key("x-gateway-request-id") {
        response
    } else {
        crate::data_plane::with_model_request_id(response, &request_id)
    };
    response
        .extensions_mut()
        .insert(crate::client_error::ExecutionObserved);
    response
}

/// 只收集正文，不提前 commit；外层完成响应变换与校验后才提交 Core
async fn collect_endpoint_response(
    started: StartedExecution,
    passthrough: bool,
) -> Result<MiddlewareResponse, MiddlewareError> {
    let mut execution = PendingExecution::new(started.session);
    let session = execution
        .session_mut()
        .ok_or(MiddlewareError::InvalidState)?;
    let events = session.collect_uncommitted().await;
    let transformed = events
        .as_ref()
        .is_ok_and(|events| events.iter().any(ProviderEvent::middleware_transformed));
    let (response, framing) = match events {
        Ok(events) => match endpoint_body(events, passthrough) {
            Some((body, framing)) => {
                let mut response =
                    endpoint_http_response(session, Body::from(body), "application/json");
                if passthrough
                    && let Some(value) = session
                        .response_headers()
                        .iter()
                        .find(|header| header.name().eq_ignore_ascii_case("content-type"))
                        .and_then(|header| {
                            HeaderValue::from_maybe_shared(header.value().clone()).ok()
                        })
                {
                    response.headers_mut().insert(CONTENT_TYPE, value);
                }
                (response, framing)
            }
            None => (invalid_upstream_response(), MiddlewareFraming::RawBytes),
        },
        Err(error) => (engine_error_response(&error), MiddlewareFraming::RawBytes),
    };
    let response = crate::data_plane::with_model_request_id(response, &started.request_id);
    buffered_endpoint_response(response, framing, transformed, execution).await
}

pub(super) async fn buffered_endpoint_response(
    response: Response,
    framing: MiddlewareFraming,
    transformed: bool,
    execution: PendingExecution,
) -> Result<MiddlewareResponse, MiddlewareError> {
    let (parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, usize::MAX)
        .await
        .map_err(|_| MiddlewareError::Fault)?;
    Ok(pending_execution_response(
        OPENAI_PROTOCOL.to_owned(),
        parts.status.as_u16(),
        encode_headers(&parts.headers),
        MiddlewareFrame::new(bytes, framing, true).with_transformed(transformed),
        execution,
    ))
}

fn endpoint_body(
    events: Vec<ProviderEvent>,
    passthrough: bool,
) -> Option<(Bytes, MiddlewareFraming)> {
    let mut body = None;
    for event in events {
        let (_, wire) = event.into_parts();
        let Some(wire) = wire.filter(|wire| wire.protocol() == OPENAI_PROTOCOL) else {
            continue;
        };
        let frame = if let Some(json) = wire.raw_json_body() {
            (json.clone(), MiddlewareFraming::JsonDocument)
        } else if passthrough && let Some(raw) = wire.into_raw_http_body() {
            (raw, MiddlewareFraming::RawBytes)
        } else {
            continue;
        };
        if body.replace(frame).is_some() {
            return None;
        }
    }
    body
}

pub(super) fn endpoint_http_response(
    session: &dyn ExecutionSession,
    body: Body,
    content_type: &'static str,
) -> Response {
    let mut response = Response::new(body);
    *response.status_mut() = session
        .response_status_code()
        .and_then(|status| StatusCode::from_u16(status).ok())
        .filter(StatusCode::is_success)
        .unwrap_or(StatusCode::OK);
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    for (_, name, value) in forwardable_response_headers(session.response_headers()) {
        response.headers_mut().append(name, value);
    }
    response
}

fn invalid_upstream_response() -> Response {
    protocol_error_response(
        StatusCode::BAD_GATEWAY,
        ProtocolErrorBody {
            error: ProtocolError {
                kind: "server_error",
                code: "invalid_upstream_response",
                message: "The gateway could not forward the upstream response.".to_owned(),
                param: None,
            },
        },
    )
    .into_response()
}
