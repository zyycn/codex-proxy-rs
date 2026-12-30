//! Responses WebSocket 入站请求与下行事件的纯协议映射

use crate::client_error::capacity_error_for_client;
use crate::data_plane::body::RequestDecodeError;
use crate::data_plane::generation::DecodedGenerationRequest;
use crate::data_plane::headers::forwardable_response_headers;

use axum::http::{HeaderValue, StatusCode};
use gateway_core::engine::EngineError;
use gateway_core::error::{GatewayError, ProviderError, ProviderErrorKind};
use gateway_core::event::ProviderResponseHeader;
use gateway_protocol::http::{RESPONSE_REQUEST_ID_HEADERS, preferred_response_request_id};
use gateway_protocol::openai::is_model_refresh_header;
use serde_json::{Map, Value, json};
use thiserror::Error;

use crate::data_plane::error::{gateway_error_contract, gateway_error_from_engine};

use super::super::{
    ProtocolErrorBody,
    request::{OpenAiRequestHeaders, RequestDecodeSource},
};

/// 使用连接级请求头和 Provider 上下文解码官方 `response.create` 文本帧
///
/// 缺省 `stream` 等价于 WebSocket 固有的流式语义；显式 `false` 会被拒绝
///
/// # Errors
///
/// 帧不是合法 JSON object、消息类型错误、显式关闭 stream，或 Responses 请求
/// 无法映射到 canonical operation 时返回不包含正文内容的稳定错误
pub fn decode_response_create_with_context(
    payload: &str,
    request_headers: &OpenAiRequestHeaders,
) -> Result<DecodedGenerationRequest, ResponseCreateFrameError> {
    decode_response_create_body(parse_create_body(payload)?, request_headers)
}

/// 只识别需要本地准入的创建帧，其余文本不在网关解释
pub(super) fn is_response_create(payload: &str) -> bool {
    #[derive(serde::Deserialize)]
    struct FrameType {
        #[serde(rename = "type")]
        message_type: String,
    }
    // 只投影类型，避免为排队的大型 response.create 再构造完整 JSON 树
    match serde_json::from_str::<FrameType>(payload) {
        Ok(frame) => frame.message_type == "response.create",
        // struct 投影拒绝重复 type；沿用创建解码器的 JSON object 语义，
        // 避免这类创建请求绕过准入进入透传路径
        Err(_) => serde_json::from_str::<Value>(payload).is_ok_and(|frame| {
            frame.get("type").and_then(Value::as_str) == Some("response.create")
        }),
    }
}

// 入场时直接复用已解析的正文，排队时才使用只读类型投影
pub(super) fn parse_create_body(
    payload: &str,
) -> Result<Map<String, Value>, ResponseCreateFrameError> {
    let Value::Object(mut body) = serde_json::from_str::<Value>(payload)
        .map_err(|_| ResponseCreateFrameError::InvalidJson)?
    else {
        return Err(ResponseCreateFrameError::ExpectedObject);
    };
    // 保持剩余字段顺序，避免末尾元数据交换到模型等路由字段之前
    match body.shift_remove("type") {
        Some(Value::String(message_type)) if message_type == "response.create" => {}
        _ => return Err(ResponseCreateFrameError::UnsupportedType),
    }
    Ok(body)
}

pub(super) fn decode_response_create_body(
    body: Map<String, Value>,
    request_headers: &OpenAiRequestHeaders,
) -> Result<DecodedGenerationRequest, ResponseCreateFrameError> {
    if matches!(body.get("stream"), Some(value) if value.as_bool() != Some(true)) {
        return Err(ResponseCreateFrameError::StreamingRequired);
    }
    super::super::request::decode_request_object(
        body,
        request_headers,
        RequestDecodeSource::WebSocketFrame,
    )
    .map_err(ResponseCreateFrameError::Request)
}

/// `response.create` 帧的稳定安全错误
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ResponseCreateFrameError {
    /// 文本不是合法 JSON
    #[error("response.create frame must be valid JSON")]
    InvalidJson,
    /// 顶层不是 object
    #[error("response.create frame must be a JSON object")]
    ExpectedObject,
    /// `type` 缺失或不是 `response.create`
    #[error("unsupported Responses WebSocket message type")]
    UnsupportedType,
    /// WebSocket 请求显式声明 `stream=false`
    #[error("Responses WebSocket requests require stream=true")]
    StreamingRequired,
    /// 内层 Responses 请求无法映射到 canonical operation
    #[error(transparent)]
    Request(RequestDecodeError),
}

impl ResponseCreateFrameError {
    pub(super) fn protocol_body(&self) -> ProtocolErrorBody {
        match self {
            Self::Request(error) => error.protocol_body(),
            Self::InvalidJson => RequestDecodeError::MalformedJson.protocol_body(),
            Self::ExpectedObject => RequestDecodeError::ExpectedObject.protocol_body(),
            Self::UnsupportedType => RequestDecodeError::InvalidValue {
                field: "type".to_owned(),
            }
            .protocol_body(),
            Self::StreamingRequired => RequestDecodeError::InvalidValue {
                field: "stream".to_owned(),
            }
            .protocol_body(),
        }
    }
}

pub(super) fn response_metadata_event(
    request_id: &str,
    response_headers: &[ProviderResponseHeader],
) -> String {
    let mut headers = response_event_headers(response_headers);
    let client_request_id = preferred_response_request_id(|name| headers.get(name)?.as_str())
        .unwrap_or(request_id)
        .to_owned();
    headers
        .entry("x-request-id".to_owned())
        .or_insert(Value::String(client_request_id));
    json!({
        "type": "response.metadata",
        "headers": headers,
    })
    .to_string()
}

fn response_event_headers(response_headers: &[ProviderResponseHeader]) -> Map<String, Value> {
    let mut headers = Map::new();
    for (_, name, http_value) in forwardable_response_headers(response_headers) {
        if is_model_refresh_header(name.as_str()) {
            continue;
        }
        let Ok(value) = std::str::from_utf8(http_value.as_bytes()) else {
            continue;
        };
        if RESPONSE_REQUEST_ID_HEADERS.contains(&name.as_str())
            && (value.trim().is_empty() || http_value.to_str().is_err())
        {
            continue;
        }
        // 官方 WS 事件使用 string map，无法表达同名多值；后值保持既有覆盖语义
        headers.insert(name.as_str().to_owned(), Value::String(value.to_owned()));
    }
    headers
}

pub(super) fn engine_error_event(
    error: &EngineError,
    request_id: &str,
    opening_headers: Option<&[ProviderResponseHeader]>,
) -> String {
    let gateway = gateway_error_from_engine(error);
    let provider = match error {
        // 已交付前导后只采用明确的客户端响应，其他流内错误沿用网关错误合同
        EngineError::Provider(provider)
            if opening_headers.is_some()
                || provider.client_visible_upstream_response().is_some() =>
        {
            Some(provider)
        }
        _ => None,
    };
    let upstream = provider.and_then(|error| error.client_visible_upstream_response());
    // 最终失败响应优先于会话快照，避免混入先前 attempt 或 opening 的关联头
    let mut headers = if let Some((provider, response)) = provider.zip(upstream) {
        let mut headers = response.headers().to_vec();
        provider.extend_client_retry_headers(&mut headers, &[]);
        response_event_headers(&headers)
    } else {
        response_event_headers(opening_headers.unwrap_or_default())
    };
    if upstream.is_none() {
        // 会话 opening 身份不证明当前失败属于该请求；仅保留其他允许的会话头
        for name in RESPONSE_REQUEST_ID_HEADERS {
            headers.remove(name);
        }
    }
    // 无原响应关联头时使用 Provider 的失败事实；不能让旧会话 ID 遮住当前失败
    if !has_request_id(&headers)
        && let Some(request_id) = provider.and_then(|error| error.upstream_request_id())
        && let Ok(value) = HeaderValue::from_str(request_id.as_str())
        && let Ok(value) = value.to_str()
        && !value.trim().is_empty()
    {
        headers.insert("x-request-id".to_owned(), Value::String(value.to_owned()));
    }
    // 只桥接 Provider 已提取的结构化错误；原始 HTML/文本正文不成为安全 fallback 的 message
    gateway_error_event(&gateway, provider, request_id, headers).to_string()
}

pub(super) fn gateway_error_event(
    gateway: &GatewayError,
    provider: Option<&ProviderError>,
    request_id: &str,
    headers: Map<String, Value>,
) -> Value {
    let (default_status, default_type, default_code) = gateway_error_contract(gateway.kind());
    let upstream = provider.and_then(|error| error.client_visible_upstream_response());
    let status = if provider
        .is_some_and(|error| error.kind() == ProviderErrorKind::UpstreamCapacityUnavailable)
        && gateway.client_error_code() != Some("previous_response_not_found")
    {
        Some(StatusCode::SERVICE_UNAVAILABLE)
    } else {
        upstream
            .map(|response| response.status())
            .or_else(|| provider.and_then(|error| error.upstream_status()))
            .and_then(|value| StatusCode::from_u16(value).ok())
            .filter(|value| !value.is_success() && !value.is_informational())
    };
    let mut event = error_event(
        status.unwrap_or(default_status),
        gateway.client_error_type().unwrap_or(default_type),
        gateway.client_error_code().unwrap_or(default_code),
        gateway.client_message(),
        gateway.client_error_parameter(),
        Some(request_id),
        headers,
    );
    if upstream.is_none()
        && let Some(seconds) = crate::client_error::apply_retry_advice(gateway, &mut event["error"])
    {
        event["headers"]["retry-after"] = seconds.to_string().into();
    }
    event
}

fn has_request_id(headers: &Map<String, Value>) -> bool {
    preferred_response_request_id(|name| headers.get(name)?.as_str()).is_some()
}

pub(super) fn error_event(
    status: StatusCode,
    error_type: &str,
    code: &str,
    message: &str,
    param: Option<&str>,
    request_id: Option<&str>,
    mut headers: Map<String, Value>,
) -> Value {
    let mut error = Map::new();
    error.insert("type".to_owned(), Value::String(error_type.to_owned()));
    error.insert("code".to_owned(), Value::String(code.to_owned()));
    error.insert("message".to_owned(), Value::String(message.to_owned()));
    if let Some(param) = param {
        error.insert("param".to_owned(), Value::String(param.to_owned()));
    }
    let mut event = Map::new();
    event.insert("type".to_owned(), Value::String("error".to_owned()));
    event.insert("status".to_owned(), Value::Number(status.as_u16().into()));
    event.insert("error".to_owned(), Value::Object(error));
    if let Some(request_id) = request_id {
        // Codex 从本 error 事件的 headers 读 ID，独立 metadata 和顶层 request_id 不能替代
        // 网关身份独立保存；有上游关联头时不冒充或覆盖上游身份
        if !has_request_id(&headers) {
            headers.insert(
                "x-request-id".to_owned(),
                Value::String(request_id.to_owned()),
            );
        }
        headers.insert(
            "x-gateway-request-id".to_owned(),
            Value::String(request_id.to_owned()),
        );
        event.insert(
            "request_id".to_owned(),
            Value::String(request_id.to_owned()),
        );
    }
    if !headers.is_empty() {
        event.insert("headers".to_owned(), Value::Object(headers));
    }
    let event = Value::Object(event);
    capacity_error_for_client(&event).unwrap_or(event)
}

pub(super) fn connection_limit_event() -> Value {
    error_event(
        StatusCode::BAD_REQUEST,
        "invalid_request_error",
        "websocket_connection_limit_reached",
        "Responses websocket connection limit reached (60 minutes). Create a new websocket connection to continue.",
        None,
        None,
        Map::new(),
    )
}
