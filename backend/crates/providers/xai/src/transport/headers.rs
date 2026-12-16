//! 根据 Grok 会话与客户端画像生成区分敏感值的上游请求头

use std::fmt;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use gateway_core::engine::ModelRequestId;
use gateway_core::engine::middleware::MiddlewareHeader;
use gateway_core::operation::GenerateRequest;
use gateway_core::routing::UpstreamModelId;
use gateway_protocol::http::{
    is_downstream_environment_request_header, is_transport_managed_request_header,
};
use serde_json::Value;
use uuid::Uuid;

use crate::{SecretValue, XaiWireProfileState};

use super::SelectedGrokSession;

pub(crate) fn request_headers(request: &GenerateRequest) -> Vec<MiddlewareHeader> {
    request
        .protocol_payload()
        .context()
        .get("opaque_request_headers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let pair = entry.as_array().filter(|pair| pair.len() == 2)?;
            let name = pair[0].as_str()?;
            let value = STANDARD.decode(pair[1].as_str()?).ok()?;
            reqwest::header::HeaderName::from_bytes(name.as_bytes()).ok()?;
            reqwest::header::HeaderValue::from_bytes(&value).ok()?;
            Some(MiddlewareHeader::new(name, value.into()))
        })
        .collect()
}

/// 只过滤客户端原始透传头，受信中间件的显式改写由调用方按合同另行合并
pub(crate) fn managed_header(name: &str, passthrough: bool) -> bool {
    let name = name.to_ascii_lowercase();
    if matches!(
        name.as_str(),
        "user-agent" | "x-grok-client-version" | "x-grok-client-mode" | "x-grok-client-identifier"
    ) {
        return !passthrough;
    }
    is_transport_managed_request_header(&name)
        || is_downstream_environment_request_header(&name)
        // Grok 的认证、账号和画像由所选 OAuth 会话生成，业务扩展与正文不在此处理
        || matches!(
            name.as_str(),
            "authorization"
                | "cookie"
                | "cookie2"
                | "x-api-key"
                | "x-goog-api-key"
                | "content-type"
                | "accept"
                | "originator"
                | "version"
                | "chatgpt-account-id"
                | "chatgpt-project-id"
                | "openai-organization"
                | "openai-project"
                | "x-openai-actor-authorization"
                | "x-codex-installation-id"
                | "x-oai-attestation"
                | "x-oai-is"
                | "x-oai-is-update"
                | "x-xai-token-auth"
                | "x-authenticateresponse"
                | "x-grok-user-id"
                | "x-userid"
                | "x-email"
                | "x-grok-agent-id"
                | "x-grok-conv-id"
                | "x-grok-session-id"
                | "x-grok-conv-group-id"
                | "x-grok-req-id"
                | "x-grok-model-override"
                | "x-grok-experiments"
                | "idempotency-key"
        )
}

pub(crate) fn tracing_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "traceparent" | "tracestate" | "sentry-trace" | "baggage"
    )
}

/// 进程级 Grok Build 客户端身份；请求级身份在构造 headers 时单独生成
#[derive(Clone)]
pub struct GrokClientIdentity(SecretValue);

impl GrokClientIdentity {
    #[must_use]
    pub fn new() -> Self {
        Self(SecretValue::new(Uuid::new_v4().hyphenated().to_string()))
    }

    const fn value(&self) -> &SecretValue {
        &self.0
    }
}

impl Default for GrokClientIdentity {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for GrokClientIdentity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("GrokClientIdentity([PSEUDONYM])")
    }
}

/// 官方 Grok 请求头的公开或敏感取值
#[derive(Clone)]
pub enum GrokHeaderValue {
    /// 非敏感的协议元数据
    Public(String),
    /// 必须脱敏的 OAuth、身份或会话值
    Sensitive(SecretValue),
}

impl GrokHeaderValue {
    /// 仅在注入的 HTTP transport 边界处暴露取值
    #[must_use]
    pub fn expose(&self) -> &str {
        match self {
            Self::Public(value) => value,
            Self::Sensitive(value) => value.expose(),
        }
    }
}

impl fmt::Debug for GrokHeaderValue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Public(value) => formatter.debug_tuple("Public").field(value).finish(),
            Self::Sensitive(_) => formatter.write_str("Sensitive([REDACTED])"),
        }
    }
}

/// 一个官方 Grok CLI 代理请求头
#[derive(Debug, Clone)]
pub struct GrokHeader {
    name: String,
    value: GrokHeaderValue,
}

impl GrokHeader {
    /// 返回 header 名
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// 返回类型化的 header 值
    #[must_use]
    pub const fn value(&self) -> &GrokHeaderValue {
        &self.value
    }

    pub(crate) fn public(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            value: GrokHeaderValue::Public(value.into()),
        }
    }

    pub(crate) fn sensitive(name: impl Into<String>, value: SecretValue) -> Self {
        Self {
            name: name.into(),
            value: GrokHeaderValue::Sensitive(value),
        }
    }
}

pub fn build_grok_headers(
    profile: &XaiWireProfileState,
    session: &SelectedGrokSession,
    client_identity: &GrokClientIdentity,
    request_id: &ModelRequestId,
    upstream_session_id: Option<&str>,
    conversation_group_id: Option<&str>,
    model: &UpstreamModelId,
) -> Vec<GrokHeader> {
    if session.is_api_key() {
        return vec![
            GrokHeader::sensitive(
                "authorization",
                SecretValue::new(format!("Bearer {}", session.access_token().expose())),
            ),
            GrokHeader::public("content-type", "application/json"),
            GrokHeader::public("accept", "text/event-stream"),
        ];
    }
    let upstream_request_id = Uuid::new_v4().hyphenated().to_string();
    let trace_id = Uuid::new_v4().simple().to_string();
    let span_source = Uuid::new_v4().simple().to_string();
    let traceparent = format!("00-{trace_id}-{}-01", &span_source[..16]);

    let mut headers = vec![
        GrokHeader::sensitive(
            "authorization",
            SecretValue::new(format!("Bearer {}", session.access_token().expose())),
        ),
        GrokHeader::public("X-XAI-Token-Auth", "xai-grok-cli"),
        GrokHeader::public("x-authenticateresponse", "authenticate-response"),
    ];
    if !profile.passthrough() {
        headers.extend([
            GrokHeader::public("x-grok-client-version", profile.client_version()),
            GrokHeader::public("x-grok-client-mode", profile.client_mode()),
            GrokHeader::public("x-grok-client-identifier", profile.client_identifier()),
            GrokHeader::public("user-agent", profile.user_agent()),
        ]);
    }
    headers.extend([
        GrokHeader::public("content-type", "application/json"),
        GrokHeader::public("accept", "text/event-stream"),
        GrokHeader::sensitive("x-grok-req-id", SecretValue::new(upstream_request_id)),
        GrokHeader::sensitive(
            "idempotency-key",
            SecretValue::new(request_id.as_str().to_owned()),
        ),
        GrokHeader::public("traceparent", traceparent),
        GrokHeader::public("x-grok-model-override", model.as_str()),
        GrokHeader::sensitive("x-grok-agent-id", client_identity.value().clone()),
    ]);
    if let Some(user_id) = session.user_id() {
        headers.push(GrokHeader::sensitive("x-grok-user-id", user_id.clone()));
    }
    if let Some(upstream_session_id) = upstream_session_id {
        headers.push(GrokHeader::sensitive(
            "x-grok-conv-id",
            SecretValue::new(upstream_session_id.to_owned()),
        ));
        headers.push(GrokHeader::sensitive(
            "x-grok-session-id",
            SecretValue::new(upstream_session_id.to_owned()),
        ));
    }
    if let Some(group) = conversation_group_id {
        headers.push(GrokHeader::sensitive(
            "x-grok-conv-group-id",
            SecretValue::new(group),
        ));
    }
    headers
}
