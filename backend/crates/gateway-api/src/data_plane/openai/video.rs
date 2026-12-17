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
use gateway_protocol::openai::{
    OPENAI_PROTOCOL, VIDEO_MCP_VERSION, VIDEO_METADATA_TOOL, VIDEO_VIEW_TOOL,
};
use serde_json::{Value, json};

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
        && let Some(response) = control_response(&body)
    {
        return response;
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
            // 仅保留会话事实，上游认证、上传目标和 MCP 会话均由 Provider 决定
            let mut context = session_context(&headers);
            context.remove("opaque_request_headers");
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

// 下游无状态，握手与工具发现不占用上游账号，也不公开该账号的其他连接器
fn control_response(body: &[u8]) -> Option<Response> {
    #[derive(serde::Deserialize)]
    struct Message<'a> {
        jsonrpc: &'a str,
        method: &'a str,
        id: Option<Value>,
    }
    let message: Message<'_> = serde_json::from_slice(body).ok()?;
    if message.jsonrpc != "2.0" {
        return None;
    }
    if message.method == "notifications/initialized" && message.id.is_none() {
        return Some(StatusCode::ACCEPTED.into_response());
    }
    let id = message
        .id
        .filter(|id| id.is_string() || id.is_i64() || id.is_u64())?;
    let result = match message.method {
        "initialize" => json!({
            "protocolVersion":VIDEO_MCP_VERSION,
            "capabilities":{"tools":{}},
            "serverInfo":{"name":"codex-proxy-rs","version":env!("CARGO_PKG_VERSION")}
        }),
        "ping" => json!({}),
        "tools/list" => video_tools(),
        _ => return None,
    };
    Some(Json(json!({"jsonrpc":"2.0","id":id,"result":result})).into_response())
}

fn video_tools() -> Value {
    json!({"tools":[
        {
            "name": VIDEO_METADATA_TOOL,
            "description": "Read metadata for a confirmed CPR video upload.",
            "inputSchema": {
                "type":"object","required":["path"],
                "properties":{"path":{
                    "type":"object","required":["file_id","download_url"],
                    "properties":{
                        "file_id":{"type":"string"},"download_url":{"type":"string"},
                        "file_name":{"type":"string"},"mime_type":{"type":"string"},"sha256":{"type":"string"}
                    }
                }}
            }
        },
        {
            "name": VIDEO_VIEW_TOOL,
            "description": "Read frames or audio from a confirmed sediment:// file reference.",
            "inputSchema": {
                "type":"object","required":["source_ref"],
                "properties":{
                    "source_ref":{"type":"string"},"start":{"type":"number"},"end":{"type":"number"},
                    "fps":{"type":"number"},"cursor":{"type":"string"},
                    "resolution":{"oneOf":[{"type":"integer"},{"type":"object","required":["width","height"],
                        "properties":{"width":{"type":"integer"},"height":{"type":"integer"}}}]},
                    "modalities":{"type":"array","items":{"enum":["frames","audio"]}}
                }
            }
        }
    ]})
}
