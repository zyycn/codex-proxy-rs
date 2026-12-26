//! Responses HTTP 入口的认证和解码

use super::{ingress, request::decode_decompressed};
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
    body::Body,
    extract::{Extension, State, connect_info::ConnectInfo},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use gateway_core::operation::Operation;
use std::{net::SocketAddr, time::Instant};

/// `POST /v1/responses`
pub(crate) async fn responses(
    State(state): State<ApiState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    ingress_id: Option<Extension<tower_http::request_id::RequestId>>,
    ingress_started: Option<Extension<IngressStarted>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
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
    let (mut decoded, received) = match ingress::receive(
        body,
        &headers,
        maximum_body_bytes,
        ingress_started.map(|Extension(start)| start.0),
    )
    .await
    .and_then(|received| {
        decode_decompressed(&received.body, &headers).map(|decoded| (decoded, received))
    }) {
        Ok(decoded) => decoded,
        Err(error) => {
            return super::super::error::protocol_error_response(
                StatusCode::BAD_REQUEST,
                error.protocol_body(),
            );
        }
    };
    // 仅全量流式输入可能需要借用索引，连接池不会通过弱引用保留请求正文
    let digests = received.digests.filter(|_| {
        decoded.metadata().stream()
            && decoded
                .metadata()
                .continuation()
                .previous_response_id()
                .is_none()
    });
    if let (Some(index), Operation::Generate(request)) = (&digests, &mut decoded.operation) {
        request.set_string_digests(index);
    }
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
            request_body_bytes: received.encoded_bytes,
            middleware_body: received.body,
        },
        None,
    )
    .await
}
