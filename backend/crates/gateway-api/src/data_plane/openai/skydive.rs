//! OpenAI Skydive 语音通话预检、Statsig 初始化、信令与反馈上报的 HTTP adapter

use std::borrow::Cow;
use std::net::SocketAddr;

use axum::{
    Router,
    body::Bytes,
    extract::{ConnectInfo, Extension, Request, State},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::{MethodFilter, on, post},
};
use gateway_core::engine::execution::{ClientTransport, ExecutionSession, StartedExecution};
use gateway_core::event::{ProviderEvent, ProviderResponseHeader};
use gateway_core::operation::{
    Operation, ProviderHttpHeader, ProviderHttpMethod, ProviderHttpRequest, RawHttpPayload,
};
use gateway_protocol::openai::OPENAI_PROTOCOL;

use crate::{
    ApiState,
    data_plane::{
        auth::{
            ClientKeyHeaders, authenticate_openai_skydive_client, client_access_error_response,
        },
        body::{RequestDecodeError, decompress_request_body},
        error::{
            engine_error_response, gateway_error_response, openai_error_response,
            protocol_error_response,
        },
        headers::{
            passthrough_request_headers, response_connection_options,
            response_header_is_forwardable,
        },
        middleware::PendingExecution,
        with_model_request_id,
    },
    request_context::request_client_context,
};

pub(crate) const SKYDIVE_REALTIME_SD_PATH: &str = "/v1/openai/realtime/sd";
pub(crate) const SKYDIVE_FEEDBACK_COMPLETE_PATH: &str =
    "/v1/openai/backend-api/conversation/voice/skydive/feedback/complete";
pub(crate) const SKYDIVE_TBO_PRIMARY_PATH: &str = "/v1/openai/backend-api/tbo/primary";
pub(crate) const SKYDIVE_WHAM_USAGE_PATH: &str = "/v1/openai/backend-api/wham/usage";
pub(crate) const SKYDIVE_AB_INITIALIZE_PATH: &str = "/v1/openai/ab/initialize";

const SKYDIVE_REALTIME_SD_ENDPOINT: &str = "skydive-realtime-sd";
const SKYDIVE_FEEDBACK_COMPLETE_ENDPOINT: &str = "skydive-feedback-complete";
const SKYDIVE_TBO_PRIMARY_ENDPOINT: &str = "skydive-tbo-primary";
const SKYDIVE_WHAM_USAGE_ENDPOINT: &str = "skydive-wham-usage";
const SKYDIVE_AB_INITIALIZE_ENDPOINT: &str = "skydive-ab-initialize";

pub(crate) fn router() -> Router<ApiState> {
    Router::new()
        .route(SKYDIVE_REALTIME_SD_PATH, post(realtime_sd))
        .route(SKYDIVE_FEEDBACK_COMPLETE_PATH, post(feedback_complete))
        .route(
            SKYDIVE_TBO_PRIMARY_PATH,
            on(MethodFilter::GET, tbo_primary).head(skydive_head),
        )
        .route(
            SKYDIVE_WHAM_USAGE_PATH,
            on(MethodFilter::GET, wham_usage).head(skydive_head),
        )
        .route(SKYDIVE_AB_INITIALIZE_PATH, post(ab_initialize))
}

async fn skydive_head() -> StatusCode {
    StatusCode::METHOD_NOT_ALLOWED
}

async fn realtime_sd(
    State(state): State<ApiState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    uri: Uri,
    headers: HeaderMap,
    request: Request,
) -> Response {
    execute_skydive_request(
        state,
        connect_info,
        uri,
        headers,
        request,
        SkydiveIngressSpec {
            endpoint: SKYDIVE_REALTIME_SD_ENDPOINT,
            method: ProviderHttpMethod::Post,
            accepted_auth: ClientKeyHeaders::Bearer,
            require_json_object: false,
        },
    )
    .await
}

async fn feedback_complete(
    State(state): State<ApiState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    uri: Uri,
    headers: HeaderMap,
    request: Request,
) -> Response {
    execute_skydive_request(
        state,
        connect_info,
        uri,
        headers,
        request,
        SkydiveIngressSpec {
            endpoint: SKYDIVE_FEEDBACK_COMPLETE_ENDPOINT,
            method: ProviderHttpMethod::Post,
            accepted_auth: ClientKeyHeaders::Bearer,
            require_json_object: false,
        },
    )
    .await
}

async fn tbo_primary(
    State(state): State<ApiState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    uri: Uri,
    headers: HeaderMap,
    request: Request,
) -> Response {
    execute_skydive_request(
        state,
        connect_info,
        uri,
        headers,
        request,
        SkydiveIngressSpec {
            endpoint: SKYDIVE_TBO_PRIMARY_ENDPOINT,
            method: ProviderHttpMethod::Get,
            accepted_auth: ClientKeyHeaders::Bearer,
            require_json_object: false,
        },
    )
    .await
}

async fn wham_usage(
    State(state): State<ApiState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    uri: Uri,
    headers: HeaderMap,
    request: Request,
) -> Response {
    execute_skydive_request(
        state,
        connect_info,
        uri,
        headers,
        request,
        SkydiveIngressSpec {
            endpoint: SKYDIVE_WHAM_USAGE_ENDPOINT,
            method: ProviderHttpMethod::Get,
            accepted_auth: ClientKeyHeaders::Bearer,
            require_json_object: false,
        },
    )
    .await
}

async fn ab_initialize(
    State(state): State<ApiState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    uri: Uri,
    headers: HeaderMap,
    request: Request,
) -> Response {
    execute_skydive_request(
        state,
        connect_info,
        uri,
        headers,
        request,
        SkydiveIngressSpec {
            endpoint: SKYDIVE_AB_INITIALIZE_ENDPOINT,
            method: ProviderHttpMethod::Post,
            accepted_auth: ClientKeyHeaders::OpenAiStatsig,
            require_json_object: true,
        },
    )
    .await
}

#[derive(Clone, Copy)]
struct SkydiveIngressSpec {
    endpoint: &'static str,
    method: ProviderHttpMethod,
    accepted_auth: ClientKeyHeaders,
    require_json_object: bool,
}

async fn execute_skydive_request(
    state: ApiState,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    uri: Uri,
    headers: HeaderMap,
    request: Request,
    spec: SkydiveIngressSpec,
) -> Response {
    let service = state.data_plane();
    let client =
        match authenticate_openai_skydive_client(service, &headers, spec.accepted_auth).await {
            Ok(client) => client,
            Err(error) => return client_access_error_response(error),
        };
    let max_body_bytes = client.snapshot().responses_max_decompressed_body_bytes();
    let body = match spec.method {
        ProviderHttpMethod::Get => match read_empty_get_body(request).await {
            Ok(()) => Bytes::new(),
            Err(response) => return response,
        },
        ProviderHttpMethod::Post => {
            let body = match read_decompressed_body(request, &headers, max_body_bytes).await {
                Ok(body) => body,
                Err(response) => return response,
            };
            if spec.require_json_object
                && let Err(decode_error) = validate_top_level_json_object(&body)
            {
                return protocol_error_response(
                    StatusCode::BAD_REQUEST,
                    decode_error.protocol_body(),
                );
            }
            body
        }
    };
    let protocol_headers = filter_skydive_request_headers(&headers);
    let payload = match RawHttpPayload::new(OPENAI_PROTOCOL, body) {
        Ok(payload) => payload,
        Err(_) => return invalid_skydive_request(),
    };
    let operation = match ProviderHttpRequest::new(
        spec.endpoint,
        spec.method,
        uri.query().map(str::to_owned),
        protocol_headers,
        payload,
    ) {
        Ok(operation) => operation,
        Err(_) => return invalid_skydive_request(),
    };
    let origin = request_client_context(
        &headers,
        connect_info.map(|Extension(ConnectInfo(address))| address),
    );
    let mut prepared = match service.execution().prepare_execution(client).await {
        Ok(prepared) => prepared,
        Err(error) => return gateway_error_response(&error),
    };
    if let Some(origin) = crate::middleware::current() {
        prepared = prepared.with_extension_scope(origin.extensions);
    }
    let request_id = prepared.request_id().clone();
    let started = match service
        .start_openai_endpoint(
            prepared,
            Operation::ProviderHttp(operation),
            None,
            origin,
            uri.path().to_owned(),
            ClientTransport::HttpJson,
        )
        .await
    {
        Ok(started) => started,
        Err(error) => return with_model_request_id(gateway_error_response(&error), &request_id),
    };
    collect_skydive_response(started).await
}

async fn read_empty_get_body(request: Request) -> Result<(), Response> {
    match axum::body::to_bytes(request.into_body(), 1).await {
        Ok(bytes) if bytes.is_empty() => Ok(()),
        _ => Err(openai_error_response(
            StatusCode::BAD_REQUEST,
            "GET Skydive requests cannot carry a request body.",
            "invalid_request_error",
            "invalid_request",
        )
        .into_response()),
    }
}

fn validate_top_level_json_object(body: &[u8]) -> Result<(), RequestDecodeError> {
    gateway_protocol::request::validate_top_level_json_object(body).map_err(|error| match error {
        gateway_protocol::request::JsonObjectSyntaxError::MalformedJson => {
            RequestDecodeError::MalformedJson
        }
        gateway_protocol::request::JsonObjectSyntaxError::ExpectedObject => {
            RequestDecodeError::ExpectedObject
        }
    })
}

async fn read_decompressed_body(
    request: Request,
    headers: &HeaderMap,
    max_body_bytes: usize,
) -> Result<Bytes, Response> {
    let raw = axum::body::to_bytes(request.into_body(), max_body_bytes)
        .await
        .map_err(|_| {
            openai_error_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                &format!("Request body exceeds the allowed size ({max_body_bytes} bytes)."),
                "invalid_request_error",
                "request_too_large",
            )
            .into_response()
        })?;
    match decompress_request_body(&raw, headers, max_body_bytes) {
        Ok(Cow::Borrowed(_)) => Ok(raw),
        Ok(Cow::Owned(decoded)) => Ok(Bytes::from(decoded)),
        Err(error @ RequestDecodeError::DecompressedBodyTooLarge { .. }) => Err(
            protocol_error_response(StatusCode::PAYLOAD_TOO_LARGE, error.protocol_body()),
        ),
        Err(error @ RequestDecodeError::UnsupportedContentEncoding { .. }) => Err(
            protocol_error_response(StatusCode::BAD_REQUEST, error.protocol_body()),
        ),
        Err(_) => Err(openai_error_response(
            StatusCode::BAD_REQUEST,
            "Compressed request body could not be decoded.",
            "invalid_request_error",
            "invalid_content_encoding",
        )
        .into_response()),
    }
}

fn filter_skydive_request_headers(headers: &HeaderMap) -> Vec<ProviderHttpHeader> {
    passthrough_request_headers(headers)
        .map(|(name, value)| {
            ProviderHttpHeader::new(name.as_str(), Bytes::copy_from_slice(value.as_bytes()))
        })
        .collect()
}

async fn collect_skydive_response(started: StartedExecution) -> Response {
    let request_id = started.request_id;
    let response = collect_skydive_session(started.session).await;
    with_model_request_id(response, &request_id)
}

async fn collect_skydive_session(session: Box<dyn ExecutionSession>) -> Response {
    let mut execution = PendingExecution::new(session);
    let Some(session) = execution.session_mut() else {
        return invalid_upstream_response();
    };
    let events = match session.collect_uncommitted().await {
        Ok(events) => events,
        Err(error) => {
            let response = engine_error_response(&error);
            return execution.record_response_status(response).await;
        }
    };
    let Some(body) = skydive_response_body(events) else {
        let response = execution
            .record_response_status(invalid_upstream_response())
            .await;
        execution.cancel_and_finalize().await;
        return response;
    };
    let status = match session.response_status_code() {
        None => StatusCode::OK,
        Some(status) => match StatusCode::from_u16(status) {
            Ok(status) if status.is_success() => status,
            _ => {
                let response = execution
                    .record_response_status(invalid_upstream_response())
                    .await;
                execution.cancel_and_finalize().await;
                return response;
            }
        },
    };
    let mut response = Response::new(axum::body::Body::from(body));
    *response.status_mut() = status;
    for (name, value) in skydive_forwarded_response_headers(session.response_headers()) {
        if name == header::CONTENT_TYPE {
            response.headers_mut().insert(name, value);
        } else {
            response.headers_mut().append(name, value);
        }
    }
    let Some(session) = execution.session_mut() else {
        return invalid_upstream_response();
    };
    if let Err(error) = session.commit_downstream(Some(status.as_u16())).await {
        execution.cancel_and_finalize().await;
        let response = engine_error_response(&error);
        return execution.record_response_status(response).await;
    }
    if !session.is_finalized() {
        execution.cancel_and_finalize().await;
        return invalid_upstream_response();
    }
    execution.disarm();
    response
}

fn skydive_forwarded_response_headers(
    headers: &[ProviderResponseHeader],
) -> Vec<(HeaderName, HeaderValue)> {
    let connection_options = response_connection_options(headers);
    headers
        .iter()
        .filter(|header| {
            header.name().eq_ignore_ascii_case("content-type")
                || response_header_is_forwardable(header.name(), &connection_options)
        })
        .filter_map(|header| {
            Some((
                HeaderName::from_bytes(header.name().as_bytes()).ok()?,
                HeaderValue::from_bytes(header.value()).ok()?,
            ))
        })
        .collect()
}

fn skydive_response_body(events: Vec<ProviderEvent>) -> Option<Bytes> {
    let mut body = None;
    for event in events {
        let (_, wire) = event.into_parts();
        let Some(wire) = wire.filter(|wire| wire.protocol() == OPENAI_PROTOCOL) else {
            continue;
        };
        let raw = wire.into_raw_http_body()?;
        if body.replace(raw).is_some() {
            return None;
        }
    }
    body
}

fn invalid_skydive_request() -> Response {
    openai_error_response(
        StatusCode::BAD_REQUEST,
        "OpenAI Skydive request is invalid.",
        "invalid_request_error",
        "invalid_request",
    )
    .into_response()
}

fn invalid_upstream_response() -> Response {
    openai_error_response(
        StatusCode::BAD_GATEWAY,
        "The gateway could not forward the OpenAI Skydive response.",
        "server_error",
        "invalid_upstream_response",
    )
    .into_response()
}
