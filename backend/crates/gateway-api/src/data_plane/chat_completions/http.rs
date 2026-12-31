//! Chat HTTP 入口保留原始协议，由目标 Provider 直接转换

use std::net::SocketAddr;

use axum::{
    body::Bytes,
    extract::{Extension, State, connect_info::ConnectInfo},
    http::{
        HeaderMap, StatusCode,
        header::{CONTENT_ENCODING, CONTENT_LENGTH},
    },
    response::Response,
};
use gateway_core::operation::{GenerateRequest, Operation, ProtocolPayload};
use gateway_protocol::chat_completions::{self, CHAT_PROTOCOL};

use crate::ApiState;
use crate::data_plane::{
    auth::{ClientKeyHeaders, authenticate_client, client_access_error_response},
    body::{RequestDecodeError, decompress_request_bytes},
    error::{gateway_error_response, protocol_error_response},
    generation::{
        ContinuationIntent, DecodedGenerationRequest, GenerationEndpoint, GenerationHttpRequest,
        GenerationRequestMetadata, execute_prepared_generation,
    },
    headers::session_context,
};

pub(in crate::data_plane) async fn chat_completions(
    State(state): State<ApiState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    ingress_id: Option<Extension<tower_http::request_id::RequestId>>,
    mut headers: HeaderMap,
    body: Bytes,
) -> Response {
    let service = state.data_plane().clone();
    let client = match authenticate_client(&service, &headers, ClientKeyHeaders::Bearer).await {
        Ok(client) => client,
        Err(error) => return client_access_error_response(error),
    };
    let maximum = client.snapshot().responses_max_decompressed_body_bytes();
    let body = match decompress_request_bytes(body, &headers, maximum) {
        Ok(body) => body,
        Err(error) => {
            return protocol_error_response(StatusCode::BAD_REQUEST, error.protocol_body());
        }
    };
    headers.remove(CONTENT_ENCODING);
    headers.remove(CONTENT_LENGTH);
    let decoded = match decode_request(&body, &headers) {
        Ok(decoded) => decoded,
        Err(error) => {
            return protocol_error_response(StatusCode::BAD_REQUEST, error.protocol_body());
        }
    };
    let prepared = match service.execution().prepare_execution(client).await {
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
            input: GenerationEndpoint::Chat.input(decoded),
            middleware_body: body,
        },
        None,
    )
    .await
}

pub(in crate::data_plane) fn decode_request(
    body: &Bytes,
    headers: &HeaderMap,
) -> Result<DecodedGenerationRequest, RequestDecodeError> {
    let Ok(payload) = ProtocolPayload::from_json_bytes(CHAT_PROTOCOL, body.clone()) else {
        // Core 只接受对象，失败时仍由 Chat 区分 JSON 损坏和顶层类型错误
        chat_completions::parse_request(body)?;
        return Err(RequestDecodeError::CanonicalContract {
            field: "chat request".to_owned(),
        });
    };
    let payload = payload.with_context(session_context(headers));
    let parsed = payload.body();
    chat_completions::validate_request(parsed)?;
    let model = parsed
        .get("model")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let stream = parsed
        .get("stream")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    Ok(DecodedGenerationRequest {
        operation: Operation::Generate(GenerateRequest::from_protocol_payload(payload)),
        metadata: GenerationRequestMetadata {
            requested_model: model,
            stream,
            continuation: ContinuationIntent::None,
            client_ip: None,
            user_agent: None,
        },
    })
}
