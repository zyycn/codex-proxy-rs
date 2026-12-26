//! OpenAI 听写入口，解析单文件表单并按客户端格式交付转写文本

use std::{collections::HashSet, net::SocketAddr};

use axum::{
    body::{Body, Bytes},
    extract::{ConnectInfo, DefaultBodyLimit, Extension, FromRequest, Multipart, Request, State},
    http::{HeaderMap, header::CONTENT_TYPE},
    response::{IntoResponse, Response},
};
use gateway_core::{
    engine::execution::ClientTransport,
    error::{GatewayError, GatewayErrorKind},
    operation::{
        Operation, OperationKind, ProviderHttpMethod, ProviderHttpRequest, RawHttpPayload,
    },
};
use gateway_protocol::openai::OPENAI_PROTOCOL;

use super::{
    TRANSCRIPTIONS_PATH, authenticate_openai_client,
    endpoints::{DecodedEndpoint, EndpointBody, provider_endpoint_response},
};
use crate::{
    ApiState,
    data_plane::{
        auth::client_access_error_response, headers::session_context, middleware::RequestInput,
    },
    middleware::headers::encode_headers,
    request_context::request_client_context,
};

pub(super) async fn transcribe(
    State(state): State<ApiState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    request: Request,
) -> Response {
    let service = state.data_plane();
    let headers = request.headers();
    let client = match authenticate_openai_client(service, headers).await {
        Ok(client) => client,
        Err(error) => return client_access_error_response(error),
    };
    let (client_ip, user_agent) = request_client_context(
        headers,
        connect_info.map(|Extension(ConnectInfo(address))| address),
    );
    let headers = encode_headers(headers);
    let body = match Bytes::from_request(request, &()).await {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    provider_endpoint_response(
        service.clone(),
        client,
        RequestInput {
            endpoint: TRANSCRIPTIONS_PATH.to_owned(),
            protocol: OPENAI_PROTOCOL.to_owned(),
            operation: Some(OperationKind::ProviderHttp),
            transport: ClientTransport::HttpJson,
            model_hint: None,
            headers,
            body,
        },
        client_ip,
        user_agent,
        decode,
    )
    .await
}

fn invalid(message: &'static str) -> GatewayError {
    GatewayError::new(GatewayErrorKind::InvalidRequest, message)
}

async fn decode(body: Bytes, headers: HeaderMap) -> Result<DecodedEndpoint, GatewayError> {
    if headers.get_all(CONTENT_TYPE).iter().count() != 1 {
        return Err(invalid(
            "Transcription requires a single multipart/form-data Content-Type.",
        ));
    }
    let mut context = session_context(&headers);
    let mut request = Request::new(Body::from(body));
    *request.headers_mut() = headers;
    DefaultBodyLimit::disable().apply(&mut request);
    let mut form = Multipart::from_request(request, &())
        .await
        .map_err(|_| invalid("Transcription requires multipart/form-data with a boundary."))?;

    let mut audio = None;
    let mut seen = HashSet::new();
    let mut render: fn(Bytes) -> Option<EndpointBody> = render_json;
    let malformed = |_| invalid("Invalid transcription multipart body.");
    while let Some(field) = form.next_field().await.map_err(malformed)? {
        let name = field
            .name()
            .ok_or_else(|| invalid("Transcription fields must have names."))?;
        if !seen.insert(name.to_owned()) {
            return Err(invalid("Duplicate transcription field."));
        }
        if name == "file" {
            // 文件名可能包含本地路径，仅保留扩展名及 MIME 主类型
            if let Some((_, extension)) = field.file_name().and_then(|name| name.rsplit_once('.'))
                && !extension.is_empty()
                && extension.bytes().all(|b| b.is_ascii_alphanumeric())
            {
                context.insert("file_extension".into(), extension.into());
            }
            if let Some(mime) = field.content_type().and_then(|mime| mime.split(';').next()) {
                context.insert("file_type".into(), mime.into());
            }
            let bytes = field.bytes().await.map_err(malformed)?;
            if bytes.is_empty() {
                return Err(invalid("Transcription requires a non-empty audio file."));
            }
            audio = Some(bytes);
            continue;
        }
        if field.file_name().is_some() {
            return Err(invalid("Only the file field may contain an audio upload."));
        }
        let name = name.to_owned();
        let bytes = field.bytes().await.map_err(malformed)?;
        let value = std::str::from_utf8(&bytes)
            .map_err(|_| invalid("Transcription fields must be UTF-8."))?
            .trim();
        match name.as_str() {
            // Codex 没有可选模型和提示词，兼容客户端的标准表单字段
            "model" | "prompt" => {}
            "language" if value.is_empty() => {}
            "language" => {
                context.insert("language".into(), value.into());
            }
            "response_format" => {
                render = match value {
                    "json" => render_json,
                    "text" => render_text,
                    _ => {
                        return Err(invalid(
                            "Transcription response_format must be json or text.",
                        ));
                    }
                }
            }
            "stream" if value == "false" => {}
            "stream" => return Err(invalid("Streaming transcription is not supported.")),
            _ => return Err(invalid("Unsupported transcription field.")),
        }
    }
    let audio = audio.ok_or_else(|| invalid("Transcription requires a file field."))?;
    let payload = RawHttpPayload::new(OPENAI_PROTOCOL, audio)
        .map_err(|_| invalid("Invalid transcription body."))?;
    let request = ProviderHttpRequest::new(
        "transcribe",
        ProviderHttpMethod::Post,
        None,
        Vec::new(),
        payload.with_context(context),
    )
    .map_err(|_| invalid("Invalid transcription request."))?;
    Ok(DecodedEndpoint {
        operation: Operation::ProviderHttp(request),
        render,
    })
}

// 只交付转写文字，不能下发上游账号的资源指针和会话元数据
#[derive(serde::Deserialize, serde::Serialize)]
struct Transcript {
    text: String,
}

fn render_json(body: Bytes) -> Option<EndpointBody> {
    let transcript = serde_json::from_slice::<Transcript>(&body).ok()?;
    Some(EndpointBody::Json(
        serde_json::to_vec(&transcript).ok()?.into(),
    ))
}

fn render_text(body: Bytes) -> Option<EndpointBody> {
    let transcript = serde_json::from_slice::<Transcript>(&body).ok()?;
    Some(EndpointBody::Text(transcript.text))
}
