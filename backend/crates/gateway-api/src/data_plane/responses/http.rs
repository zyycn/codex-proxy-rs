//! Responses HTTP 入口的认证和解码

use super::request::decode_request_with_body;
use crate::{
    ApiState,
    data_plane::{
        auth::{ClientKeyHeaders, authenticate_client, client_access_error_response},
        error::gateway_error_response,
        generation::{GenerationEndpoint, GenerationHttpRequest, execute_prepared_generation},
        router::IngressStarted,
    },
};
use axum::{
    body::Bytes,
    extract::{Extension, State, connect_info::ConnectInfo},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use std::{net::SocketAddr, time::Instant};

/// `POST /v1/responses`
pub(crate) async fn responses(
    State(state): State<ApiState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    ingress_id: Option<Extension<tower_http::request_id::RequestId>>,
    ingress_started: Option<Extension<IngressStarted>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    // Bytes extractor 已读完传输正文；此时尚未认证、解压或解析 JSON
    let mut encodings = headers.get_all(axum::http::header::CONTENT_ENCODING).iter();
    let encoding = match (encodings.next(), encodings.next()) {
        (None, _) => "identity",
        (Some(value), None) => value
            .to_str()
            .ok()
            .and_then(|value| {
                ["identity", "gzip", "deflate", "zstd"]
                    .into_iter()
                    .find(|known| known.eq_ignore_ascii_case(value.trim()))
            })
            .unwrap_or("other"),
        _ => "other",
    };
    tracing::info!(target: "request_trace", stage = "http.body.received",
        receive_ms = ingress_started.map(|Extension(start)| start.0.elapsed().as_millis()),
        encoded_bytes = body.len(), content_encoding = encoding,
        "HTTP request body received");
    let service = state.data_plane().clone();
    let started = Instant::now();
    let authentication = authenticate_client(&service, &headers, ClientKeyHeaders::Bearer).await;
    tracing::info!(target: "request_trace", stage = "http.auth.finished",
        auth_ms = started.elapsed().as_millis(), accepted = authentication.is_ok(),
        "HTTP request authentication finished");
    let client = match authentication {
        Ok(client) => client,
        Err(error) => return client_access_error_response(error),
    };
    let maximum_body_bytes = client.snapshot().responses_max_decompressed_body_bytes();
    let (decoded, middleware_body) =
        match decode_request_with_body(&body, &headers, maximum_body_bytes) {
            Ok(decoded) => decoded,
            Err(error) => {
                return super::super::error::protocol_error_response(
                    StatusCode::BAD_REQUEST,
                    error.protocol_body(),
                );
            }
        };
    let execution = service.execution();
    let started = Instant::now();
    let preparation = execution.prepare_execution(client).await;
    tracing::info!(target: "request_trace", stage = "http.execution.prepared",
        prepare_ms = started.elapsed().as_millis(), accepted = preparation.is_ok(),
        "HTTP execution preparation finished");
    let prepared = match preparation {
        Ok(prepared) => prepared,
        Err(error) => return gateway_error_response(&error),
    };
    execute_prepared_generation(
        service,
        prepared,
        GenerationHttpRequest {
            peer_address: connect_info.map(|Extension(ConnectInfo(address))| address),
            ingress_id,
            headers,
            input: GenerationEndpoint::Responses.input(decoded),
            middleware_body,
        },
        None,
    )
    .await
}
