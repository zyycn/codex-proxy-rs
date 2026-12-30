//! 上游响应元数据提取辅助

use std::{borrow::Cow, fmt, time::SystemTime};

use bytes::Bytes;
use gateway_protocol::openai::events::{
    ParsedRateLimits, is_codex_quota_header_name, is_rate_limit_header_name,
};
use gateway_protocol::openai::{MODEL_ETAG_HEADER, MODELS_ETAG_HEADER};
use reqwest::header::{HeaderMap, SET_COOKIE};

use super::diagnostics::CodexUpstreamDiagnostics;
use super::{CodexBackendTransport, ResponseChunk};

pub(crate) enum ModelRefreshHint<'a> {
    Catalog(Cow<'a, str>),
    Model(Cow<'a, str>),
}

impl CodexResponseMetadata {
    pub(crate) fn model_refresh_hint(
        &self,
        transport: CodexBackendTransport,
    ) -> Option<ModelRefreshHint<'_>> {
        if let Some(tag) = self.models_etag.as_deref() {
            return Some(ModelRefreshHint::Catalog(tag.into()));
        }
        // WebSocket 握手先于选定本轮模型，只接受整份目录的提示
        if transport != CodexBackendTransport::HttpSse {
            return None;
        }
        let (_, value) = self
            .client_headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(MODEL_ETAG_HEADER))?;
        let tag = std::str::from_utf8(value).ok()?.trim();
        (!tag.is_empty()).then_some(ModelRefreshHint::Model(tag.into()))
    }
}

impl ResponseChunk {
    pub(crate) fn model_refresh_hint(&self) -> Option<ModelRefreshHint<'_>> {
        let Self::WebSocket(_, Some(event)) = self else {
            return None;
        };
        if event.get("type")?.as_str()? != "codex.response.metadata" {
            return None;
        }
        let headers = event.get("headers")?.as_object()?;
        // Codex 只从本帧标量头读取提示，同帧优先整份目录
        let read = |name: &str| {
            let (_, value) = headers
                .iter()
                .rev()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))?;
            match value {
                serde_json::Value::String(tag) if !tag.trim().is_empty() => {
                    Some(Cow::Borrowed(tag.trim()))
                }
                serde_json::Value::Number(_) | serde_json::Value::Bool(_) => {
                    Some(Cow::Owned(value.to_string()))
                }
                _ => None,
            }
        };
        read(MODELS_ETAG_HEADER)
            .map(ModelRefreshHint::Catalog)
            .or_else(|| read(MODEL_ETAG_HEADER).map(ModelRefreshHint::Model))
    }
}

/// 额度事实与采集时间一起跨越流缓冲和持久化等待
#[derive(Debug, Clone)]
pub struct CodexRateLimitObservation {
    pub rate_limits: ParsedRateLimits,
    pub observed_at: SystemTime,
}

/// Codex Responses 上游响应元数据
#[derive(Clone, Default, PartialEq, Eq)]
pub struct CodexResponseMetadata {
    /// 模型目录版本
    pub models_etag: Option<String>,
    /// 上游是否声明响应包含 reasoning
    pub reasoning_included: bool,
    /// 允许交给 Core 的普通响应头；名称和值保持 transport 观察到的顺序与字节
    pub client_headers: Vec<(String, Bytes)>,
}

impl fmt::Debug for CodexResponseMetadata {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CodexResponseMetadata")
            .field("models_etag", &self.models_etag)
            .field("reasoning_included", &self.reasoning_included)
            .field("client_header_count", &self.client_headers.len())
            .finish()
    }
}

pub(super) fn diagnostics(
    status_code: Option<u16>,
    headers: &HeaderMap,
) -> CodexUpstreamDiagnostics {
    CodexUpstreamDiagnostics::from_headers(status_code, headers)
}

pub(super) fn turn_state(headers: &HeaderMap) -> Option<String> {
    headers
        .get("x-codex-turn-state")
        .and_then(|value| value.to_str().ok())
        .map(ToString::to_string)
}

pub(super) fn set_cookie_headers(headers: &HeaderMap) -> Vec<String> {
    headers
        .get_all(SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok().map(ToString::to_string))
        .collect()
}

pub(super) fn rate_limit_headers(headers: &HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .filter(|(name, _)| is_rate_limit_header_name(name.as_str()))
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|value| (name.as_str().to_string(), value.to_string()))
        })
        .collect()
}

pub(super) fn response_metadata(headers: &HeaderMap) -> CodexResponseMetadata {
    response_metadata_from_client_headers(client_headers(headers))
}

/// 直接交付上游正文时，保留与原始字节匹配的 Content-Type
pub(super) fn raw_response_metadata(headers: &HeaderMap) -> CodexResponseMetadata {
    let mut forwarded = client_headers(headers);
    forwarded.extend(
        headers
            .get_all(reqwest::header::CONTENT_TYPE)
            .iter()
            .map(|value| {
                (
                    "content-type".to_owned(),
                    Bytes::copy_from_slice(value.as_bytes()),
                )
            }),
    );
    response_metadata_from_client_headers(forwarded)
}

/// 提取响应中可交给客户端 adapter 的普通头
///
/// 账号身份、凭据、cookie、逐跳头和已经由 adapter 重建的 framing 在进入 Core 前剔除；
/// 其余名称和值保持 HeaderMap 的多值顺序和原始字节
pub(super) fn client_headers(headers: &HeaderMap) -> Vec<(String, Bytes)> {
    filter_client_headers(headers.iter().map(|(name, value)| {
        (
            name.as_str().to_owned(),
            Bytes::copy_from_slice(value.as_bytes()),
        )
    }))
}

pub(super) fn merge_response_metadata(
    metadata: &mut CodexResponseMetadata,
    headers: impl IntoIterator<Item = (String, String)>,
) {
    for (name, value) in filter_client_headers(
        headers
            .into_iter()
            .map(|(name, value)| (name, Bytes::from(value))),
    ) {
        observe_typed_response_header(metadata, &name, &value);
        metadata.client_headers.push((name, value));
    }
}

fn response_metadata_from_client_headers(
    client_headers: Vec<(String, Bytes)>,
) -> CodexResponseMetadata {
    let mut metadata = CodexResponseMetadata::default();
    for (name, value) in &client_headers {
        observe_typed_response_header(&mut metadata, name, value);
    }
    metadata.client_headers = client_headers;
    metadata
}

fn observe_typed_response_header(metadata: &mut CodexResponseMetadata, name: &str, value: &[u8]) {
    let Ok(value) = std::str::from_utf8(value) else {
        return;
    };
    let value = value.trim();
    if value.is_empty() {
        return;
    }
    match name.trim().to_ascii_lowercase().as_str() {
        MODELS_ETAG_HEADER => metadata.models_etag = Some(value.to_string()),
        "x-reasoning-included" => metadata.reasoning_included = true,
        _ => {}
    }
}

fn filter_client_headers(
    headers: impl IntoIterator<Item = (String, Bytes)>,
) -> Vec<(String, Bytes)> {
    let headers = headers.into_iter().collect::<Vec<_>>();
    let connection_options = headers
        .iter()
        .filter(|(name, _)| name.trim().eq_ignore_ascii_case("connection"))
        .filter_map(|(_, value)| std::str::from_utf8(value).ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_ascii_lowercase)
        .collect::<Vec<_>>();

    headers
        .into_iter()
        .filter(|(name, _)| client_response_header_is_forwardable(name, &connection_options))
        .collect()
}

fn client_response_header_is_forwardable(name: &str, connection_options: &[String]) -> bool {
    gateway_protocol::http::response_header_is_forwardable(name, connection_options)
        && !gateway_protocol::openai::is_private_response_header(name)
        && !is_codex_quota_header_name(name.trim())
}
