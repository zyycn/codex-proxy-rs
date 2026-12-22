//! 第三方客户端的视频直传控制请求与受限 MCP 调用入口

use std::{collections::HashMap, net::SocketAddr};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{ConnectInfo, Extension, MatchedPath, Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use gateway_core::{
    engine::execution::ClientTransport,
    error::{GatewayError, GatewayErrorKind},
    operation::{
        Operation, OperationKind, ProviderHttpMethod, ProviderHttpRequest, RawHttpPayload,
    },
};
use gateway_protocol::openai::{OPENAI_PROTOCOL, mcp};

use crate::{
    ApiState,
    data_plane::{
        auth::{ClientKeyHeaders, authenticate_client, client_access_error_response},
        headers::session_context,
        middleware::RequestInput,
    },
    middleware::headers::encode_headers,
    request_context::request_client_context,
};

use super::endpoints::provider_endpoint_response;

const FILES: &str = "/v1/openai/backend-api/files";
const UPLOADED: &str = "/v1/openai/backend-api/files/{file_id}/uploaded";
const MCP: &str = "/v1/openai/backend-api/ps/mcp";

pub(super) fn router() -> Router<ApiState> {
    Router::new()
        .route(FILES, post(video))
        .route(UPLOADED, post(video))
        .route(MCP, post(video))
}

async fn video(
    State(state): State<ApiState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    path: MatchedPath,
    Path(mut params): Path<HashMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let service = state.data_plane();
    let client = match authenticate_client(service, &headers, ClientKeyHeaders::Bearer).await {
        Ok(client) => client,
        Err(error) => return client_access_error_response(error),
    };
    if path.as_str() == MCP
        && let Some(response) = mcp::control_response(&body)
    {
        return match response {
            mcp::ControlResponse::Accepted => StatusCode::ACCEPTED.into_response(),
            mcp::ControlResponse::Reply(body) => Json(body).into_response(),
        };
    }
    let (client_ip, user_agent) = request_client_context(
        &headers,
        connect_info.map(|Extension(ConnectInfo(address))| address),
    );
    let endpoint = match path.as_str() {
        FILES => "video-files",
        UPLOADED => "video-uploaded",
        _ => "video-mcp",
    };
    let file_id = params.remove("file_id");
    provider_endpoint_response(
        service.clone(),
        client,
        RequestInput {
            endpoint: path.as_str().to_owned(),
            protocol: OPENAI_PROTOCOL.to_owned(),
            operation: Some(OperationKind::ProviderHttp),
            transport: ClientTransport::HttpJson,
            model_hint: None,
            headers: encode_headers(&headers),
            body,
        },
        client_ip,
        user_agent,
        async move |body, headers| {
            // 入站凭据已过滤，画像、业务扩展头和会话隔离由 Provider 按端点处理
            let mut context = session_context(&headers);
            if let Some(id) = file_id {
                context.insert("file_id".into(), id.into());
            }
            let invalid =
                |_| GatewayError::new(GatewayErrorKind::InvalidRequest, "Invalid video request.");
            let payload = RawHttpPayload::new(OPENAI_PROTOCOL, body).map_err(invalid)?;
            ProviderHttpRequest::new(
                endpoint,
                ProviderHttpMethod::Post,
                None,
                Vec::new(),
                payload.with_context(context),
            )
            .map(Operation::ProviderHttp)
            .map_err(invalid)
        },
    )
    .await
}
