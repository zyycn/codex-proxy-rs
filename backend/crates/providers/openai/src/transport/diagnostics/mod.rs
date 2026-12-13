//! 在 transport 边界采集的上游响应诊断信息

pub(crate) mod evidence;

use super::client::CodexClientVisibleUpstreamResponse;
use super::protocol::responses::{ResponsesSseFailure, UsageLimitWindow, upstream_error_object};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use gateway_protocol::http::{RESPONSE_REQUEST_ID_HEADERS, preferred_response_request_id};
use reqwest::{StatusCode, header::HeaderMap};
use serde_json::Value;

const IDENTITY_AUTHORIZATION_ERROR_HEADER: &str = "x-openai-authorization-error";
const IDENTITY_ERROR_JSON_HEADER: &str = "x-error-json";
/// 上游拒绝相对业务 payload 的发送阶段
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexUpstreamSendPhase {
    /// DNS/TCP/TLS/WS opening 阶段，业务 payload 尚未发送
    BeforePayload,
    /// 上游已收到业务 payload，并返回了明确拒绝
    AfterPayload,
    /// 无法证明 payload 是否到达上游
    Ambiguous,
}

/// Transport 边界对上游失败的分类
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodexFailureCategory {
    ModelUnsupported,
    CredentialExpired,
    IdentityVerificationRequired,
    Banned,
    /// 当前用量窗口已经耗尽，但存在自动恢复的重置时间
    UsageLimitExhausted,
    RateLimited,
    /// 当前 turn 的限流交给客户端等待，不据此推导账号级冷却
    TurnRateLimited,
    /// 上游 API 支出已达上限，本次请求终止，作用范围由原始错误码标识
    SpendLimitExceeded,
    QuotaExhausted,
    CloudflareChallenge,
    CloudflarePathBlocked,
    InvalidRequest,
    PermissionDenied,
    Timeout,
    /// 模型容量暂时不足，只影响当前请求，不证明账号健康异常
    CapacityUnavailable,
    /// Flex 容量不足是当前请求的终止错误，不冷却账号或自动重放
    FlexUnavailable,
    Unavailable,
    Transport,
}

/// 一次已分类的上游拒绝及其可持久化事实
pub struct CodexUpstreamFailure {
    pub(crate) upstream_fields: gateway_core::upstream::UpstreamFailureFields,
    pub(crate) status: Option<StatusCode>,
    pub(crate) code: Option<String>,
    pub(crate) client_message: Option<String>,
    pub(crate) client_code: Option<String>,
    pub(crate) client_error_type: Option<String>,
    /// HTTP 错误正文或 SSE error/response.failed 的原始 JSON data
    pub(crate) raw_body: String,
    pub(crate) client_response: Option<Box<CodexClientVisibleUpstreamResponse>>,
    pub(crate) identity_error_code: Option<String>,
    usage_limit: UsageLimitWindow,
    pub(crate) retry_after_seconds: Option<u64>,
    /// 上游错误头声明不再重试当前账号
    pub(crate) no_more_retry: bool,
    pub(crate) request_id: Option<String>,
    pub(crate) response_origin: Option<url::Url>,
    pub(crate) set_cookie_headers: Vec<String>,
    pub(crate) rate_limit_headers: Vec<(String, String)>,
    pub(crate) headers_observed_at: Option<std::time::SystemTime>,
    pub(crate) send_phase: CodexUpstreamSendPhase,
    category: CodexFailureCategory,
}

impl CodexUpstreamFailure {
    /// 用完整 HTTP 响应事实构造并分类一次上游拒绝
    #[expect(
        clippy::too_many_arguments,
        reason = "the classifier consumes one flat set of transport response facts"
    )]
    pub fn from_response(
        status: StatusCode,
        body: &str,
        retry_after_seconds: Option<u64>,
        diagnostics: &CodexUpstreamDiagnostics,
        client_response: Option<&CodexClientVisibleUpstreamResponse>,
        set_cookie_headers: &[String],
        rate_limit_headers: &[(String, String)],
        send_phase: CodexUpstreamSendPhase,
    ) -> Self {
        let mut fields = ParsedUpstreamError::from_http_response(body);
        fields.upstream_fields.status = Some(status.as_u16());
        let category = classify_upstream_failure(
            UpstreamFailureSource::HttpResponse,
            Some(status),
            body,
            &fields,
            diagnostics.identity_authorization_error.as_deref(),
            diagnostics.identity_error_code.as_deref(),
        );
        Self {
            status: Some(status),
            upstream_fields: fields.upstream_fields,
            code: fields.code.clone(),
            client_message: fields.client_message,
            client_code: fields.code,
            client_error_type: fields.error_type,
            raw_body: body.to_owned(),
            client_response: client_response.cloned().map(Box::new),
            identity_error_code: diagnostics.identity_error_code.clone(),
            usage_limit: fields.usage_limit,
            retry_after_seconds,
            no_more_retry: gateway_protocol::openai::events::upstream_no_more_retry_from_body(body),
            request_id: diagnostics.request_id.clone(),
            response_origin: diagnostics.response_origin.clone(),
            set_cookie_headers: set_cookie_headers.to_vec(),
            rate_limit_headers: rate_limit_headers.to_vec(),
            headers_observed_at: diagnostics.headers_observed_at,
            send_phase,
            category,
        }
    }

    pub(crate) fn from_sse_failure(
        failure: &ResponsesSseFailure,
        diagnostics: &CodexUpstreamDiagnostics,
        set_cookie_headers: &[String],
        rate_limit_headers: &[(String, String)],
        send_phase: CodexUpstreamSendPhase,
    ) -> Self {
        let fields = ParsedUpstreamError {
            upstream_fields: gateway_core::upstream::UpstreamFailureFields {
                status: failure.explicit_status_code,
                code: failure.upstream_code.clone(),
                error_type: failure.upstream_type.clone(),
                message: failure.upstream_message.clone(),
            },
            code: failure.upstream_code.clone(),
            error_type: failure.upstream_type.clone(),
            message: failure.message.clone(),
            client_message: Some(failure.message.clone()),
            usage_limit: failure.usage_limit,
        };
        let status = failure
            .explicit_status_code
            .and_then(|code| StatusCode::from_u16(code).ok());
        let category = classify_upstream_failure(
            UpstreamFailureSource::SseFailure,
            status,
            "",
            &fields,
            diagnostics.identity_authorization_error.as_deref(),
            diagnostics.identity_error_code.as_deref(),
        );
        Self {
            status,
            upstream_fields: fields.upstream_fields,
            code: fields.code.clone(),
            client_message: Some(fields.message),
            client_code: fields.code,
            client_error_type: fields.error_type,
            raw_body: failure.raw_body().to_owned(),
            client_response: None,
            identity_error_code: diagnostics.identity_error_code.clone(),
            usage_limit: fields.usage_limit,
            retry_after_seconds: failure.retry_after_seconds,
            no_more_retry: failure.no_more_retry,
            request_id: failure
                .request_id
                .clone()
                .or_else(|| diagnostics.request_id.clone()),
            response_origin: diagnostics.response_origin.clone(),
            set_cookie_headers: set_cookie_headers.to_vec(),
            rate_limit_headers: rate_limit_headers.to_vec(),
            headers_observed_at: diagnostics.headers_observed_at,
            send_phase,
            category,
        }
    }

    pub(crate) fn account_usage_limit(&self) -> UsageLimitWindow {
        self.usage_limit.for_headers(
            self.rate_limit_headers
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_str())),
        )
    }

    /// 返回上游失败分类
    #[must_use]
    pub const fn category(&self) -> CodexFailureCategory {
        self.category
    }

    /// 明确的 503 server_error 允许有界恢复，不把普通 5xx 当作容量或账号故障
    pub(crate) fn is_retryable_server_error(&self) -> bool {
        self.category == CodexFailureCategory::Unavailable
            && self.status == Some(StatusCode::SERVICE_UNAVAILABLE)
            && self
                .code
                .as_deref()
                .is_some_and(|code| code.trim().eq_ignore_ascii_case("server_error"))
    }

    /// 只对明确识别的账号、容量拒绝或 503 server_error 提供重放资格
    #[must_use]
    pub fn replay_is_safe(&self) -> bool {
        !matches!(self.send_phase, CodexUpstreamSendPhase::Ambiguous)
            && (self.is_retryable_server_error()
                || matches!(
                    self.category,
                    CodexFailureCategory::ModelUnsupported
                        | CodexFailureCategory::CredentialExpired
                        | CodexFailureCategory::IdentityVerificationRequired
                        | CodexFailureCategory::Banned
                        | CodexFailureCategory::UsageLimitExhausted
                        | CodexFailureCategory::RateLimited
                        | CodexFailureCategory::QuotaExhausted
                        | CodexFailureCategory::CloudflareChallenge
                        | CodexFailureCategory::CloudflarePathBlocked
                        | CodexFailureCategory::CapacityUnavailable
                ))
    }

    pub(crate) fn subscription_sharing_limited(&self) -> bool {
        self.code
            .as_deref()
            .is_some_and(is_subscription_sharing_limit)
    }

    pub(crate) fn upstream_code(&self) -> Option<&str> {
        self.code.as_deref().or(self.identity_error_code.as_deref())
    }
}

fn is_subscription_sharing_limit(code: &str) -> bool {
    code.trim()
        .eq_ignore_ascii_case("subscription_sharing_usage_limit_exceeded")
}

struct ParsedUpstreamError {
    upstream_fields: gateway_core::upstream::UpstreamFailureFields,
    code: Option<String>,
    error_type: Option<String>,
    message: String,
    client_message: Option<String>,
    usage_limit: UsageLimitWindow,
}

impl ParsedUpstreamError {
    fn from_http_response(body: &str) -> Self {
        let Ok(value) = serde_json::from_str::<Value>(body) else {
            return Self {
                upstream_fields: gateway_core::upstream::UpstreamFailureFields {
                    status: None,
                    code: None,
                    error_type: None,
                    message: None,
                },
                code: None,
                error_type: None,
                message: body.to_owned(),
                client_message: None,
                usage_limit: UsageLimitWindow::default(),
            };
        };
        let error = upstream_error_object(&value);
        let code_value = error.get("code").or_else(|| value.get("code"));
        let upstream_fields = gateway_core::upstream::UpstreamFailureFields {
            status: None,
            code: code_value.and_then(Value::as_str).map(str::to_owned),
            error_type: error
                .get("type")
                .or_else(|| value.get("type"))
                .and_then(Value::as_str)
                .map(str::to_owned),
            message: error
                .get("message")
                .or_else(|| value.get("message"))
                .and_then(Value::as_str)
                .map(str::to_owned),
        };
        let error_type = error
            .get("type")
            .or_else(|| value.get("type"))
            .and_then(Value::as_str)
            .and_then(non_empty_owned);
        let client_message = error
            .get("message")
            .or_else(|| value.get("message"))
            .and_then(Value::as_str)
            .and_then(non_empty_owned);
        let code = code_value
            .and_then(Value::as_str)
            .filter(|code| !code.trim().is_empty())
            .map(str::to_owned);
        let message = client_message
            .clone()
            .or_else(|| error.as_str().and_then(non_empty_owned))
            .unwrap_or_else(|| body.to_owned());
        Self {
            upstream_fields,
            code,
            error_type,
            message,
            client_message,
            usage_limit: UsageLimitWindow::from_payload(&value),
        }
    }
}

#[derive(Clone, Copy)]
enum UpstreamFailureSource {
    HttpResponse,
    SseFailure,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct CodexUpstreamDiagnostics {
    /// 响应头的采集时间，不随正文消费或连接复用推进
    pub headers_observed_at: Option<std::time::SystemTime>,
    pub status_code: Option<u16>,
    pub request_id: Option<String>,
    pub identity_authorization_error: Option<String>,
    pub identity_error_code: Option<String>,
    pub trace_headers: Vec<(String, String)>,
    /// 实际响应所属 URL；WebSocket 沿用实际 opening，不能使用本次候选目标
    pub response_origin: Option<url::Url>,
}

impl std::fmt::Debug for CodexUpstreamDiagnostics {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CodexUpstreamDiagnostics")
            .field("status_code", &self.status_code)
            .field("request_id", &self.request_id)
            .field(
                "identity_authorization_error",
                &self.identity_authorization_error,
            )
            .field("identity_error_code", &self.identity_error_code)
            .field("trace_headers", &self.trace_headers)
            .field(
                "response_origin",
                &self.response_origin.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

impl CodexUpstreamDiagnostics {
    pub(crate) fn with_response_origin(mut self, url: Option<url::Url>) -> Self {
        self.response_origin = url;
        self
    }

    pub(crate) fn error_event_request_id(value: &Value) -> Option<String> {
        let headers = value.get("headers")?.as_object()?;
        let mut mapped = HeaderMap::new();
        for (name, value) in headers {
            let Ok(name) = reqwest::header::HeaderName::from_bytes(name.as_bytes()) else {
                continue;
            };
            if !RESPONSE_REQUEST_ID_HEADERS.contains(&name.as_str()) {
                continue;
            }
            // 与官方 wrapped error 一致，只接受合法 HTTP 标量头；任意对象和数组不作 ID
            let value = match value {
                Value::String(value) => value.clone(),
                Value::Number(_) | Value::Bool(_) => value.to_string(),
                _ => continue,
            };
            if let Ok(value) = reqwest::header::HeaderValue::from_str(&value) {
                mapped.insert(name, value);
            }
        }
        preferred_response_request_id(|name| mapped.get(name)?.to_str().ok())
            .map(str::trim)
            .map(str::to_owned)
    }

    pub fn from_headers(status_code: Option<u16>, headers: &HeaderMap) -> Self {
        Self {
            headers_observed_at: Some(std::time::SystemTime::now()),
            status_code,
            request_id: preferred_response_request_id(|name| headers.get(name)?.to_str().ok())
                .map(str::trim)
                .map(str::to_owned),
            identity_authorization_error: header_value(
                headers,
                IDENTITY_AUTHORIZATION_ERROR_HEADER,
            ),
            identity_error_code: header_value(headers, IDENTITY_ERROR_JSON_HEADER)
                .and_then(|encoded| decode_identity_error_code(&encoded)),
            trace_headers: trace_headers(headers),
            response_origin: None,
        }
    }

    pub fn with_status(status_code: u16) -> Self {
        Self {
            status_code: Some(status_code),
            ..Self::default()
        }
    }

    pub fn is_empty(&self) -> bool {
        self.status_code.is_none()
            && self.request_id.is_none()
            && self.identity_authorization_error.is_none()
            && self.identity_error_code.is_none()
            && self.trace_headers.is_empty()
    }
}

fn trace_headers(headers: &HeaderMap) -> Vec<(String, String)> {
    RESPONSE_REQUEST_ID_HEADERS
        .iter()
        .chain([&"cf-ray"])
        .filter_map(|name| header_value(headers, name).map(|value| ((*name).to_string(), value)))
        .collect()
}

fn header_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
}

fn decode_identity_error_code(encoded: &str) -> Option<String> {
    let decoded = STANDARD.decode(encoded).ok()?;
    serde_json::from_slice::<Value>(&decoded)
        .ok()?
        .pointer("/error/code")?
        .as_str()
        .filter(|code| !code.trim().is_empty())
        .map(ToString::to_string)
}

fn classify_upstream_failure(
    source: UpstreamFailureSource,
    status: Option<StatusCode>,
    body: &str,
    fields: &ParsedUpstreamError,
    identity_authorization_error: Option<&str>,
    identity_error_code: Option<&str>,
) -> CodexFailureCategory {
    // 互联环路是确定的路由拒绝，不按通用 5xx 重试或降低账号健康度
    if gateway_protocol::peer::is_routing_loop(status.map(|s| s.as_u16()), fields.code.as_deref()) {
        return CodexFailureCategory::InvalidRequest;
    }
    let code = normalized(fields.code.as_deref());
    let error_type = normalized(fields.error_type.as_deref());
    let identity_code = normalized(identity_error_code);
    let identity_authorization = normalized(identity_authorization_error);
    let message = fields.message.to_ascii_lowercase();
    let body = body.to_ascii_lowercase();

    if code == "flex_unavailable" {
        return CodexFailureCategory::FlexUnavailable;
    }
    // 应用限额也会返回此码，具体作用域由知道账号身份的 Provider 判定
    if is_subscription_sharing_limit(&code) {
        return CodexFailureCategory::RateLimited;
    }
    if code == "turn_rate_limit_exceeded" {
        return CodexFailureCategory::TurnRateLimited;
    }
    if matches!(status, None | Some(StatusCode::TOO_MANY_REQUESTS))
        && matches!(
            fields.code.as_deref(),
            Some(
                "api_key_spend_limit_exceeded"
                    | "project_spend_limit_exceeded"
                    | "organization_spend_limit_exceeded"
            )
        )
    {
        return CodexFailureCategory::SpendLimitExceeded;
    }

    // 容量拒绝可能带 400/429/503；仅用结构化错误字段识别，不能扫描任意正文
    if is_capacity_error(
        fields.code.as_deref(),
        fields.error_type.as_deref(),
        fields.client_message.as_deref(),
    ) {
        return CodexFailureCategory::CapacityUnavailable;
    }

    // 与官方 Codex HTTP/WS 路径一致：429 只有结构化
    // `error.type=usage_limit_reached` 才能确认额度窗口耗尽；排除容量错误后才按临时限流处理
    // SSE `response.failed` 的结构化字段形态不同，保留其 code/type 语义单独分类
    if matches!(source, UpstreamFailureSource::HttpResponse)
        && status == Some(StatusCode::TOO_MANY_REQUESTS)
    {
        return if error_type == "usage_limit_reached" {
            CodexFailureCategory::UsageLimitExhausted
        } else {
            CodexFailureCategory::RateLimited
        };
    }

    // 参数值不支持属于请求错误，不能因消息提及模型而推断账号无模型权限
    // 官方 Codex 将流内 invalid_prompt 归为请求错误，不依赖 HTTP 状态码
    if code == "unsupported_value"
        || (matches!(source, UpstreamFailureSource::SseFailure) && code == "invalid_prompt")
    {
        return CodexFailureCategory::InvalidRequest;
    }

    // 对齐官方 Codex 的模型拒绝合同，消息与正文不提供账号模型资格证据
    if matches!(
        (fields.code.as_deref(), status),
        (
            Some("model_not_found"),
            None | Some(StatusCode::BAD_REQUEST | StatusCode::FORBIDDEN | StatusCode::NOT_FOUND)
        )
    ) {
        return CodexFailureCategory::ModelUnsupported;
    }
    let identity_signals = [
        identity_code.as_str(),
        identity_authorization.as_str(),
        code.as_str(),
        error_type.as_str(),
        message.as_str(),
        body.as_str(),
    ];
    if identity_signals
        .into_iter()
        .any(is_identity_verification_required)
    {
        return CodexFailureCategory::IdentityVerificationRequired;
    }
    if identity_signals.into_iter().any(is_banned_account) {
        return CodexFailureCategory::Banned;
    }
    // message/body 是自由文本，正文里偶然出现 "unauthorized" 不能证明凭证过期；
    // 只有结构化 code/type、身份错误头，或配合 401/403 状态的文本才算数
    let structured_auth_signals = [
        identity_code.as_str(),
        identity_authorization.as_str(),
        code.as_str(),
        error_type.as_str(),
    ];
    let auth_status = matches!(
        status,
        Some(StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)
    );
    if structured_auth_signals
        .into_iter()
        .any(is_expired_credential)
        || status == Some(StatusCode::UNAUTHORIZED)
        || (auth_status
            && [message.as_str(), body.as_str()]
                .into_iter()
                .any(is_expired_credential))
    {
        return CodexFailureCategory::CredentialExpired;
    }
    if status == Some(StatusCode::FORBIDDEN) && is_cloudflare_challenge(&body) {
        return CodexFailureCategory::CloudflareChallenge;
    }
    // 流内错误只传结构化字段，不能把未传入的 body 当成 HTTP 空响应
    if matches!(source, UpstreamFailureSource::HttpResponse)
        && status == Some(StatusCode::NOT_FOUND)
        && body.trim().is_empty()
    {
        return CodexFailureCategory::CloudflarePathBlocked;
    }
    let structured_failure_signals = [code.as_str(), error_type.as_str()];
    if structured_failure_signals.into_iter().any(is_quota_signal)
        || status == Some(StatusCode::PAYMENT_REQUIRED)
    {
        return CodexFailureCategory::QuotaExhausted;
    }
    if structured_failure_signals
        .into_iter()
        .any(is_usage_limit_signal)
    {
        return CodexFailureCategory::UsageLimitExhausted;
    }
    if structured_failure_signals
        .into_iter()
        .any(is_rate_limit_signal)
    {
        return CodexFailureCategory::RateLimited;
    }
    if is_usage_limit_message(&message) || is_usage_limit_message(&body) {
        return CodexFailureCategory::UsageLimitExhausted;
    }
    if is_quota_message(&message) || is_quota_message(&body) {
        return CodexFailureCategory::QuotaExhausted;
    }
    if is_rate_limit_message(&message) || is_rate_limit_message(&body) {
        return CodexFailureCategory::RateLimited;
    }
    if status == Some(StatusCode::TOO_MANY_REQUESTS) {
        return CodexFailureCategory::RateLimited;
    }
    // 流内 `error` 帧通常不带 HTTP 状态码；结构化 `invalid_request_error` 与
    // HTTP 400 是同一个上游拒绝，不能因缺少状态码而归为上游不可用
    if matches!(source, UpstreamFailureSource::SseFailure)
        && status.is_none()
        && error_type == "invalid_request_error"
    {
        return CodexFailureCategory::InvalidRequest;
    }
    match status.map(|status| status.as_u16()) {
        Some(status) => match status {
            400 | 404 | 409 | 422 => CodexFailureCategory::InvalidRequest,
            403 => CodexFailureCategory::PermissionDenied,
            408 | 504 => CodexFailureCategory::Timeout,
            500..=599 => CodexFailureCategory::Unavailable,
            _ => CodexFailureCategory::Transport,
        },
        None => CodexFailureCategory::Unavailable,
    }
}

fn normalized(value: Option<&str>) -> String {
    value.unwrap_or_default().trim().to_ascii_lowercase()
}

fn non_empty_owned(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

fn is_identity_verification_required(value: &str) -> bool {
    matches!(
        value,
        "identity_verification_required" | "verification_required"
    ) || value.contains("identity verification is required")
}

fn is_banned_account(value: &str) -> bool {
    matches!(
        value,
        "account_banned"
            | "account_deactivated"
            | "account_disabled"
            | "account_suspended"
            | "deactivated_workspace"
            | "organization_disabled"
            | "workspace_deactivated"
    ) || value.contains("account is banned")
        || value.contains("account has been banned")
        || value.contains("account deactivated")
        || value.contains("account has been deactivated")
        || value.contains("account disabled")
        || value.contains("account has been disabled")
        || value.contains("account suspended")
        || value.contains("organization has been disabled")
        || value.contains("workspace has been deactivated")
        || value.contains("deactivated_workspace")
}

fn is_expired_credential(value: &str) -> bool {
    matches!(
        value,
        "token_invalid"
            | "token_invalidated"
            | "token_expired"
            | "token_revoked"
            | "refresh_token_invalidated"
            | "unauthorized"
            | "invalid_api_key"
            | "authentication_error"
            | "access_token_expired"
    ) || value.contains("token revoked")
        || value.contains("token invalidated")
        || value.contains("token invalid")
        || value.contains("token expired")
        || value.contains("unauthorized")
        || value.contains("invalid api key")
}

fn is_usage_limit_signal(value: &str) -> bool {
    matches!(
        value,
        "usage_limit_reached"
            | "workspace_owner_usage_limit_reached"
            | "workspace_member_usage_limit_reached"
    )
}

fn is_rate_limit_signal(value: &str) -> bool {
    matches!(
        value,
        "rate_limit_exceeded" | "rate_limit_reached" | "rate_limit_error"
    )
}

fn is_quota_signal(value: &str) -> bool {
    matches!(
        value,
        "quota_exhausted"
            | "quota_exceeded"
            | "payment_required"
            | "insufficient_quota"
            | "workspace_owner_credits_depleted"
            | "workspace_member_credits_depleted"
    ) || value.starts_with("billing_limit")
}

fn is_rate_limit_message(value: &str) -> bool {
    value.contains("rate limit")
}

fn is_usage_limit_message(value: &str) -> bool {
    value.contains("usage limit")
}

fn is_quota_message(value: &str) -> bool {
    value.contains("quota") || value.contains("payment required") || value.contains("billing limit")
}

fn is_cloudflare_challenge(value: &str) -> bool {
    value.contains("cf-mitigated")
        || value.contains("cf-chl-bypass")
        || value.contains("_cf_chl")
        || value.contains("cf_chl")
        || value.contains("attention required")
        || value.contains("just a moment")
}

pub(crate) fn is_capacity_error(
    code: Option<&str>,
    error_type: Option<&str>,
    message: Option<&str>,
) -> bool {
    let code = normalized(code);
    let error_type = normalized(error_type);
    // 明确额度窗口/账号错误保留原分类，不能被描述中的容量词覆盖
    if !matches!(
        error_type.as_str(),
        "" | "server_error"
            | "service_unavailable_error"
            | "invalid_request_error"
            | "rate_limit_error"
            | "server_is_overloaded"
            | "slow_down"
    ) {
        return false;
    }
    if matches!(code.as_str(), "server_is_overloaded" | "slow_down") {
        return true;
    }
    if !matches!(
        code.as_str(),
        "" | "server_error" | "service_unavailable_error"
    ) {
        return false;
    }
    if matches!(error_type.as_str(), "server_is_overloaded" | "slow_down") {
        return true;
    }
    let message = normalized(message);
    matches!(message.as_str(), "server_is_overloaded" | "slow_down")
        || message.contains("selected model is at capacity")
        || message.contains("server is overloaded")
        || message.contains("server_overloaded")
}
