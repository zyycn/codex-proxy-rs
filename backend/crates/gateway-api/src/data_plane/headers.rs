//! 数据面入站业务头与上游响应头的公共传输边界

use axum::http::{HeaderMap, HeaderName, HeaderValue};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use gateway_core::event::ProviderResponseHeader;
use gateway_protocol::http::is_transport_managed_request_header;
use gateway_protocol::request::is_client_credential_header;
use serde_json::{Map, Value};

/// 出口统一剥离已知账号身份与单账号目录版本提示，过滤范围不随客户端选择的协议变化
pub(crate) fn response_header_is_forwardable(name: &str, connection_options: &[String]) -> bool {
    gateway_protocol::http::response_header_is_forwardable(name, connection_options)
        && !gateway_protocol::openai::is_private_response_header(name)
        && !is_upstream_catalog_etag_header(name)
}

// 网关模型目录经过多账号、别名与权限聚合且不携带 ETag，透传单账号版本提示会导致客户端每轮重拉目录
fn is_upstream_catalog_etag_header(name: &str) -> bool {
    let name = name.trim();
    name.eq_ignore_ascii_case("x-models-etag") || name.eq_ignore_ascii_case("x-model-etag")
}

pub(crate) fn response_connection_options(headers: &[ProviderResponseHeader]) -> Vec<String> {
    headers
        .iter()
        .filter(|header| header.name().trim().eq_ignore_ascii_case("connection"))
        .filter_map(|header| std::str::from_utf8(header.value()).ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

/// 中间件保留原始头名与字节，HTTP 和 WebSocket 使用同一次校验得到的 HTTP 值
pub(super) fn forwardable_response_headers(
    headers: &[ProviderResponseHeader],
) -> impl Iterator<Item = (&ProviderResponseHeader, HeaderName, HeaderValue)> {
    let connection_options = response_connection_options(headers);
    headers.iter().filter_map(move |header| {
        if !response_header_is_forwardable(header.name(), &connection_options) {
            return None;
        }
        let name = HeaderName::from_bytes(header.name().as_bytes()).ok()?;
        let value = HeaderValue::from_maybe_shared(header.value().clone()).ok()?;
        Some((header, name, value))
    })
}

pub(crate) fn passthrough_headers(headers: &HeaderMap) -> Vec<Value> {
    passthrough_request_headers(headers)
        .map(|(name, value)| {
            Value::Array(vec![
                Value::String(name.as_str().to_owned()),
                Value::String(STANDARD.encode(value.as_bytes())),
            ])
        })
        .collect()
}

/// HTTP 与 Live 保留客户端画像头，由所选 Provider 按本次请求的配置决定是否透传
pub(crate) fn passthrough_request_headers(
    headers: &HeaderMap,
) -> impl Iterator<Item = (&HeaderName, &HeaderValue)> {
    let connection_headers = headers
        .get_all("connection")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_ascii_lowercase)
        .collect::<Vec<_>>();

    headers
        .iter()
        .filter(move |(name, _)| passthrough_header_name(name.as_str(), &connection_headers))
}

fn passthrough_header_name(name: &str, connection_headers: &[String]) -> bool {
    !connection_headers
        .iter()
        .any(|connection_header| connection_header.eq_ignore_ascii_case(name))
        && !is_transport_managed_request_header(name)
        && !is_client_credential_header(name)
}

pub(crate) fn header_string(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(ToOwned::to_owned)
}

/// 共享会话头与不透明业务头，不继承 Responses 的续接和连接状态
pub(crate) fn session_context(headers: &HeaderMap) -> Map<String, Value> {
    let mut context = Map::new();
    for (key, value) in [
        (
            "session_id",
            header_string(headers, "session-id").or_else(|| header_string(headers, "session_id")),
        ),
        ("thread_id", header_string(headers, "thread-id")),
        (
            "turn_metadata",
            header_string(headers, "x-codex-turn-metadata"),
        ),
    ] {
        if let Some(value) = value {
            context.insert(key.into(), Value::String(value));
        }
    }
    let passthrough = passthrough_headers(headers);
    if !passthrough.is_empty() {
        context.insert("opaque_request_headers".into(), Value::Array(passthrough));
    }
    context
}
