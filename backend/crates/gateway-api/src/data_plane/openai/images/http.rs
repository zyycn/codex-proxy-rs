//! Codex Images 的 JSON 请求与流式响应协商

use crate::request_context::request_client_context;
use std::net::SocketAddr;

use axum::{
    body::Bytes,
    extract::{Extension, State, connect_info::ConnectInfo},
    http::HeaderMap,
    response::Response,
};
use gateway_core::engine::execution::ClientTransport;
use gateway_core::error::{GatewayError, GatewayErrorKind};
use gateway_core::operation::{
    ImageRequest, ImageRequestKind, Operation, OperationKind, RawJsonPayload,
};
use gateway_protocol::openai::OPENAI_PROTOCOL;
use serde_json::Value;

use crate::ApiState;
use crate::data_plane::middleware::RequestInput;
use crate::data_plane::{
    auth::{ClientKeyHeaders, authenticate_client, client_access_error_response},
    headers::session_context,
    openai::endpoints::provider_endpoint_response,
    openai::{IMAGE_EDITS_PATH, IMAGE_GENERATIONS_PATH},
};
use crate::middleware::headers::encode_headers;

const IMAGE_TURN_ID_CONTEXT_KEY: &str = "image_turn_id";

/// `POST /v1/images/generations`
pub(crate) async fn image_generations(
    State(state): State<ApiState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle_image_request(
        state,
        connect_info,
        headers,
        body,
        ImageRequestKind::Generation,
        IMAGE_GENERATIONS_PATH,
    )
    .await
}

/// `POST /v1/images/edits`
pub(crate) async fn image_edits(
    State(state): State<ApiState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle_image_request(
        state,
        connect_info,
        headers,
        body,
        ImageRequestKind::Edit,
        IMAGE_EDITS_PATH,
    )
    .await
}

async fn handle_image_request(
    state: ApiState,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    body: Bytes,
    kind: ImageRequestKind,
    endpoint: &'static str,
) -> Response {
    let service = state.data_plane();
    let client = match authenticate_client(service, &headers, ClientKeyHeaders::Bearer).await {
        Ok(client) => client,
        Err(error) => return client_access_error_response(error),
    };
    let (client_ip, user_agent) = request_client_context(
        &headers,
        connect_info.map(|Extension(ConnectInfo(address))| address),
    );
    let transport = image_transport(kind, &body);
    provider_endpoint_response(
        service.clone(),
        client,
        RequestInput {
            endpoint: endpoint.to_owned(),
            protocol: OPENAI_PROTOCOL.to_owned(),
            operation: Some(OperationKind::GenerateImage),
            transport,
            model_hint: None,
            headers: encode_headers(&headers),
            body,
        },
        client_ip,
        user_agent,
        move |body, headers| image_operation(body, headers, kind, transport),
    )
    .await
}

fn image_transport(kind: ImageRequestKind, body: &[u8]) -> ClientTransport {
    if kind == ImageRequestKind::Generation
        && gateway_protocol::openai::image_generation_stream(body)
    {
        ClientTransport::HttpSse
    } else {
        ClientTransport::HttpJson
    }
}

async fn image_operation(
    body: Bytes,
    mut headers: HeaderMap,
    kind: ImageRequestKind,
    transport: ClientTransport,
) -> Result<Operation, GatewayError> {
    if image_transport(kind, &body) != transport {
        return Err(GatewayError::new(
            GatewayErrorKind::InvalidRequest,
            "Image generation middleware cannot change the stream mode.",
        ));
    }
    let body = if kind == ImageRequestKind::Edit {
        super::request::normalize_edit_body(body, &mut headers).await?
    } else {
        body
    };
    let mut context = session_context(&headers);
    if let Some(turn_id) = headers
        .get("x-codex-image-turn-id")
        .and_then(|value| value.to_str().ok())
    {
        context.insert(
            IMAGE_TURN_ID_CONTEXT_KEY.to_owned(),
            Value::String(turn_id.to_owned()),
        );
    }
    let payload = RawJsonPayload::new(OPENAI_PROTOCOL, body)
        .map_err(|_| {
            GatewayError::new(
                GatewayErrorKind::Internal,
                "OpenAI protocol identifier is invalid.",
            )
        })?
        .with_context(context);
    Ok(Operation::GenerateImage(ImageRequest::from_raw_json(
        kind, payload,
    )))
}
