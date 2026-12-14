//! xAI 推理错误分类、诊断与客户端可见信息脱敏

use super::inference::{GrokInferenceTransportError, GrokInferenceTransportErrorKind};
use gateway_core::error::{ClientVisibleUpstreamError, OpaqueUpstreamValue, ProviderDiagnostic};
use gateway_core::upstream::{UpstreamFailureFields, UpstreamSendState};
use reqwest::StatusCode;
use serde_json::Value;

const UUID_TEXT_LEN: usize = 36;
const FREE_USAGE_SIGNALS: &[&str] = &[
    "subscription:free-usage-exhausted",
    "subscription_free_usage_exhausted",
    "free-usage-exhausted",
    "free_usage_exhausted",
    "usage-limit-exceeded",
    "usage_limit_exceeded",
    "free-tier-limit",
    "free_tier_limit",
    "used all the included free usage",
    "used all your free usage",
    "free quota",
    "no remaining free",
    "out of free",
    "usage resets over a rolling",
    "额度耗尽",
    "额度用完",
    "额度不足",
    "额度已用尽",
    "免费额度",
    "免费用量",
    "用量耗尽",
    "配额耗尽",
    "配额不足",
    "模型额度",
];
const ACCOUNT_QUOTA_SIGNALS: &[&str] = &[
    "personal-team-blocked:spending-limit",
    "personal_team_blocked_spending_limit",
    "quota_exceeded",
    "insufficient_quota",
];
const EMPTY_UPSTREAM_SIGNALS: &[&str] = &[
    "empty model output",
    "no content/tool_calls",
    "no client-visible content",
    "empty_upstream",
    "empty upstream",
];
const MODEL_CAPACITY_SIGNALS: &[&str] = &[
    "capacity",
    "overloaded",
    "server_busy",
    "too many concurrent",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GrokQuotaFailureKind {
    Account,
    FreeAccount,
    FreeModelUsage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GrokQuotaSignal {
    Account,
    FreeUsage,
}

pub(crate) fn classify_grok_quota_failure(
    code: Option<&str>,
    error_type: Option<&str>,
    message: Option<&str>,
) -> Option<GrokQuotaFailureKind> {
    let code = code.map(str::to_ascii_lowercase);
    let error_type = error_type.map(str::to_ascii_lowercase);
    let message = message.map(str::to_ascii_lowercase);
    // `code` 与 `type` 是稳定的上游字段，冲突的可读消息不能覆盖它们
    // 消息仅用于回退判断，或细化已确认免费额度信号的滚动窗口
    let structured_signal = code
        .as_deref()
        .and_then(classify_quota_signal)
        .or_else(|| error_type.as_deref().and_then(classify_quota_signal));
    match structured_signal {
        Some(GrokQuotaSignal::Account) => Some(GrokQuotaFailureKind::Account),
        Some(GrokQuotaSignal::FreeUsage) => Some(free_usage_failure_kind(message.as_deref())),
        None => classify_message_quota_failure(message.as_deref()),
    }
}

fn classify_quota_signal(value: &str) -> Option<GrokQuotaSignal> {
    if contains_any(value, ACCOUNT_QUOTA_SIGNALS) {
        Some(GrokQuotaSignal::Account)
    } else if contains_any(value, FREE_USAGE_SIGNALS) {
        Some(GrokQuotaSignal::FreeUsage)
    } else {
        None
    }
}

fn classify_message_quota_failure(message: Option<&str>) -> Option<GrokQuotaFailureKind> {
    match message.and_then(classify_quota_signal) {
        Some(GrokQuotaSignal::Account) => Some(GrokQuotaFailureKind::Account),
        Some(GrokQuotaSignal::FreeUsage) => Some(free_usage_failure_kind(message)),
        None => None,
    }
}

fn free_usage_failure_kind(message: Option<&str>) -> GrokQuotaFailureKind {
    if message.is_some_and(|value| value.contains("for model")) {
        GrokQuotaFailureKind::FreeModelUsage
    } else {
        GrokQuotaFailureKind::FreeAccount
    }
}

impl GrokInferenceTransportErrorKind {
    pub(super) const fn from_quota(failure: GrokQuotaFailureKind) -> Self {
        match failure {
            GrokQuotaFailureKind::Account => Self::QuotaExhausted,
            GrokQuotaFailureKind::FreeAccount => Self::FreeQuotaExhausted,
            GrokQuotaFailureKind::FreeModelUsage => Self::ModelQuotaExhausted,
        }
    }
}

impl GrokInferenceTransportError {
    pub(crate) fn indicates_model_capacity(&self) -> bool {
        self.has_signal(MODEL_CAPACITY_SIGNALS)
    }

    pub(crate) fn indicates_empty_upstream(&self) -> bool {
        self.has_signal(EMPTY_UPSTREAM_SIGNALS)
    }

    fn has_signal(&self, signals: &[&str]) -> bool {
        // 注入的 transport 可能只提供上游错误码或结构化消息
        self.diagnostic()
            .and_then(ProviderDiagnostic::code)
            .is_some_and(|code| contains_any(code, signals))
            || self
                .upstream_code()
                .is_some_and(|code| contains_any(&code.as_str().to_ascii_lowercase(), signals))
            || self
                .client_visible_upstream_error()
                .is_some_and(|detail| contains_any(&detail.message().to_ascii_lowercase(), signals))
    }
}

/// 按 HTTP 状态和正文生成错误，连接和响应头信息由网络层补齐
pub(super) fn classify_inference_error(
    status: StatusCode,
    body: &[u8],
) -> GrokInferenceTransportError {
    let metadata = inference_error_metadata(body);
    let body_failure = classify_grok_body_failure(&metadata, body);
    let kind = match status {
        StatusCode::BAD_REQUEST => match body_failure {
            Some(GrokBodyFailure::RateLimit) | None => {
                GrokInferenceTransportErrorKind::InvalidRequest
            }
            Some(failure) => failure.transport_kind(),
        },
        StatusCode::NOT_FOUND | StatusCode::CONFLICT | StatusCode::UNPROCESSABLE_ENTITY => {
            GrokInferenceTransportErrorKind::InvalidRequest
        }
        StatusCode::UNAUTHORIZED => GrokInferenceTransportErrorKind::Unauthorized,
        StatusCode::PAYMENT_REQUIRED => body_failure
            .map(GrokBodyFailure::transport_kind)
            .unwrap_or(GrokInferenceTransportErrorKind::PaymentRequired),
        StatusCode::FORBIDDEN => classify_forbidden(&metadata, body, body_failure),
        StatusCode::REQUEST_TIMEOUT => GrokInferenceTransportErrorKind::Timeout,
        StatusCode::TOO_MANY_REQUESTS => body_failure
            .map(GrokBodyFailure::transport_kind)
            .unwrap_or(GrokInferenceTransportErrorKind::RateLimited),
        status if status.is_server_error() => body_failure
            .map(GrokBodyFailure::transport_kind)
            .unwrap_or(GrokInferenceTransportErrorKind::Unavailable),
        _ => GrokInferenceTransportErrorKind::Protocol,
    };
    let (code, message) = if status == StatusCode::BAD_REQUEST && reasoning_decode_failed(&metadata)
    {
        ("reasoning_decode_failed", "上游无法解码加密的推理内容")
    } else {
        let message = match (body_failure, kind) {
            (
                Some(GrokBodyFailure::ModelCapacity),
                GrokInferenceTransportErrorKind::RateLimited,
            ) => "上游模型容量不足",
            (
                Some(GrokBodyFailure::EmptyUpstream),
                GrokInferenceTransportErrorKind::Unavailable,
            ) => "上游未返回模型响应",
            _ => kind.diagnostic_message(),
        };
        (
            body_failure.map_or("upstream_failure", GrokBodyFailure::marker),
            message,
        )
    };
    let mut error = GrokInferenceTransportError::new(kind, UpstreamSendState::Sent)
        .with_status(status.as_u16())
        .with_diagnostic(ProviderDiagnostic::new(message).with_classification("upstream", code))
        .with_upstream_failure_fields(UpstreamFailureFields {
            status: Some(status.as_u16()),
            code: metadata.original_code,
            error_type: metadata.original_error_type,
            message: metadata.original_message,
        });
    let upstream_code = metadata.code;
    if let Some(message) = metadata.client_message.as_deref() {
        error = error.with_client_visible_upstream_error(ClientVisibleUpstreamError::new(
            scrub_account_fingerprints(message),
            upstream_code.clone(),
            metadata.error_type,
        ));
    }
    if let Some(code) = upstream_code {
        error = error.with_upstream_code(OpaqueUpstreamValue::new(code));
    }
    error
}

#[derive(Default)]
struct InferenceErrorMetadata {
    original_code: Option<String>,
    original_error_type: Option<String>,
    original_message: Option<String>,
    code: Option<String>,
    error_type: Option<String>,
    message: Option<String>,
    // 仅结构化 JSON 的 message 可进入客户端协议；纯文本正文只参与内部分类
    client_message: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GrokBodyFailure {
    Quota(GrokQuotaFailureKind),
    Billing,
    EmptyUpstream,
    ModelCapacity,
    RateLimit,
}

impl GrokBodyFailure {
    fn transport_kind(self) -> GrokInferenceTransportErrorKind {
        match self {
            Self::Quota(failure) => GrokInferenceTransportErrorKind::from_quota(failure),
            Self::Billing => GrokInferenceTransportErrorKind::PaymentRequired,
            Self::EmptyUpstream => GrokInferenceTransportErrorKind::Unavailable,
            Self::ModelCapacity | Self::RateLimit => GrokInferenceTransportErrorKind::RateLimited,
        }
    }

    const fn marker(self) -> &'static str {
        match self {
            Self::Quota(GrokQuotaFailureKind::Account) => "quota_exhausted",
            Self::Quota(GrokQuotaFailureKind::FreeAccount) => "free_usage_exhausted",
            Self::Quota(GrokQuotaFailureKind::FreeModelUsage) => "model_quota_exhausted",
            Self::Billing => "billing_quota",
            Self::EmptyUpstream => "empty_upstream",
            Self::ModelCapacity => "model_capacity",
            Self::RateLimit => "rate_limit",
        }
    }
}

fn classify_grok_body_failure(
    metadata: &InferenceErrorMetadata,
    body: &[u8],
) -> Option<GrokBodyFailure> {
    let text = format!(
        "{} {}",
        inference_metadata_text(metadata),
        String::from_utf8_lossy(body).to_ascii_lowercase()
    );
    let quota_failure = classify_grok_quota_failure(
        metadata.code.as_deref(),
        metadata.error_type.as_deref(),
        Some(&text),
    );
    if let Some(
        failure @ (GrokQuotaFailureKind::FreeAccount | GrokQuotaFailureKind::FreeModelUsage),
    ) = quota_failure
    {
        return Some(GrokBodyFailure::Quota(failure));
    }
    if contains_any(
        &text,
        &[
            "billing quota",
            "insufficient_quota",
            "payment required",
            "payment failed",
            "spending limit",
            "run out of credits",
            "out of credits",
            "余额不足",
            "欠费",
            "需要付费",
        ],
    ) {
        return Some(GrokBodyFailure::Billing);
    }
    if let Some(failure) = quota_failure {
        return Some(GrokBodyFailure::Quota(failure));
    }
    if contains_any(&text, EMPTY_UPSTREAM_SIGNALS) {
        return Some(GrokBodyFailure::EmptyUpstream);
    }
    if contains_any(&text, MODEL_CAPACITY_SIGNALS) {
        return Some(GrokBodyFailure::ModelCapacity);
    }
    contains_any(
        &text,
        &[
            "rate limit",
            "rate_limit",
            "too many requests",
            "请求过于频繁",
            "速率限制",
        ],
    )
    .then_some(GrokBodyFailure::RateLimit)
}

fn inference_error_metadata(body: &[u8]) -> InferenceErrorMetadata {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        let message = String::from_utf8_lossy(body).trim().to_owned();
        return InferenceErrorMetadata {
            message: (!message.is_empty()).then_some(message),
            ..InferenceErrorMetadata::default()
        };
    };
    let Some(root) = value.as_object() else {
        return InferenceErrorMetadata::default();
    };
    let nested = root.get("error").and_then(Value::as_object);
    let message = nested
        .and_then(|error| first_string(error, &["message", "error"]))
        .or_else(|| first_string(root, &["message", "error"]));
    InferenceErrorMetadata {
        original_code: nested
            .and_then(|error| first_raw_string(error, &["code", "error_code"]))
            .or_else(|| first_raw_string(root, &["code", "error_code"])),
        original_error_type: nested
            .and_then(|error| first_raw_string(error, &["type", "error_type"]))
            .or_else(|| first_raw_string(root, &["type", "error_type"])),
        original_message: nested
            .and_then(|error| first_raw_string(error, &["message", "error"]))
            .or_else(|| first_raw_string(root, &["message", "error"])),
        code: nested
            .and_then(|error| first_string(error, &["code", "error_code"]))
            .or_else(|| first_string(root, &["code", "error_code"])),
        error_type: nested
            .and_then(|error| first_string(error, &["type", "error_type"]))
            .or_else(|| first_string(root, &["type", "error_type"])),
        client_message: message.clone(),
        message,
    }
}

fn first_raw_string(object: &serde_json::Map<String, Value>, fields: &[&str]) -> Option<String> {
    fields
        .iter()
        .find_map(|field| object.get(*field).and_then(Value::as_str))
        .map(str::to_owned)
}

fn first_string(object: &serde_json::Map<String, Value>, fields: &[&str]) -> Option<String> {
    fields
        .iter()
        .find_map(|field| object.get(*field).and_then(Value::as_str))
        .filter(|value| !value.trim().is_empty())
        .map(ToOwned::to_owned)
}

fn classify_forbidden(
    metadata: &InferenceErrorMetadata,
    body: &[u8],
    body_failure: Option<GrokBodyFailure>,
) -> GrokInferenceTransportErrorKind {
    let text = inference_metadata_text(metadata);
    let body_text = String::from_utf8_lossy(body).to_ascii_lowercase();
    if account_access_rejected(&text) || account_access_rejected(&body_text) {
        GrokInferenceTransportErrorKind::PermissionDenied
    } else if safety_rejected(&text) || safety_rejected(&body_text) {
        GrokInferenceTransportErrorKind::SafetyRejected
    } else if credential_rejected(&text) {
        GrokInferenceTransportErrorKind::Unauthorized
    } else if let Some(failure) = body_failure {
        failure.transport_kind()
    } else if model_access_denied(metadata) {
        GrokInferenceTransportErrorKind::ModelAccessDenied
    } else {
        GrokInferenceTransportErrorKind::PermissionDenied
    }
}

fn reasoning_decode_failed(metadata: &InferenceErrorMetadata) -> bool {
    let code = metadata.code.as_deref().map(str::trim).unwrap_or_default();
    let message = metadata
        .message
        .as_deref()
        .map(str::trim)
        .unwrap_or_default()
        .to_ascii_lowercase();
    if message.contains("could not decode the compaction blob") {
        return true;
    }
    if code.eq_ignore_ascii_case("invalid_encrypted_content") {
        return !message.is_empty();
    }
    if !code.is_empty() && !code.eq_ignore_ascii_case("invalid-argument") {
        return false;
    }
    if code.is_empty() && !message.contains("decrypt") {
        return false;
    }
    message.contains("encrypted_content")
        && (message.contains("decrypt") || message.contains("unmodified"))
}

fn model_access_denied(metadata: &InferenceErrorMetadata) -> bool {
    metadata.message.as_deref().is_some_and(|message| {
        let message = message.to_ascii_lowercase();
        message.contains("access to the chat endpoint is denied")
            || message.trim_matches([' ', '.', '!', '\t', '\r', '\n']) == "access denied"
    })
}

fn safety_rejected(text: &str) -> bool {
    contains_any(
        text,
        &[
            "content violates usage guidelines",
            "safety_check_type_",
            "content_filter",
            "content_policy",
            "content moderation",
            "cyber_policy",
            "new_sensitive",
            "moderation feature is not available",
            "image is sensitive",
            "text is sensitive",
            "prohibited content",
            "forbidden content",
            "request blocked by policy",
            "request rejected by policy",
            "request violates policy",
            "prompt violates policy",
            "input violates policy",
        ],
    )
}

fn account_access_rejected(text: &str) -> bool {
    contains_any(
        text,
        &[
            "account_suspended",
            "account_disabled",
            "user_suspended",
            "user_disabled",
            "subscription_required",
            "entitlement_required",
            "not_entitled",
            "plan_required",
            "permission_denied",
            "account suspended",
            "account disabled",
            "user suspended",
            "subscription required",
            "entitlement required",
            "not entitled",
        ],
    )
}

fn inference_metadata_text(metadata: &InferenceErrorMetadata) -> String {
    [
        metadata.code.as_deref().unwrap_or_default(),
        metadata.error_type.as_deref().unwrap_or_default(),
        metadata.message.as_deref().unwrap_or_default(),
    ]
    .join(" ")
    .to_ascii_lowercase()
}

fn credential_rejected(value: &str) -> bool {
    contains_any(
        value,
        &[
            "authentication",
            "unauthorized",
            "invalid token",
            "token expired",
        ],
    )
}

fn contains_any(value: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| value.contains(needle))
}

/// 把 message 中的 UUID 替换为占位符，控制字符归一为空格，
/// 使文本满足客户端可见错误的约束且不携带可定位账号的标识
pub(super) fn scrub_account_fingerprints(message: &str) -> String {
    let bytes = message.as_bytes();
    let mut scrubbed = String::with_capacity(message.len());
    let mut index = 0;
    while index < message.len() {
        if uuid_at(bytes, index) {
            scrubbed.push_str("[redacted]");
            index += UUID_TEXT_LEN;
            continue;
        }
        let character = message[index..].chars().next().expect("char boundary");
        scrubbed.push(if character.is_control() {
            ' '
        } else {
            character
        });
        index += character.len_utf8();
    }
    scrubbed
}

fn uuid_at(bytes: &[u8], index: usize) -> bool {
    let Some(candidate) = bytes.get(index..index + UUID_TEXT_LEN) else {
        return false;
    };
    if index > 0 && bytes[index - 1].is_ascii_alphanumeric() {
        return false;
    }
    if bytes
        .get(index + UUID_TEXT_LEN)
        .is_some_and(u8::is_ascii_alphanumeric)
    {
        return false;
    }
    candidate.iter().enumerate().all(|(offset, byte)| {
        if matches!(offset, 8 | 13 | 18 | 23) {
            *byte == b'-'
        } else {
            byte.is_ascii_hexdigit()
        }
    })
}

/// 上游错误可能回显密钥，在生成原文诊断和公开错误之前删除精确值
pub(crate) fn redact_key(body: &[u8], key: &str) -> Vec<u8> {
    let plain = String::from_utf8_lossy(body).replace(key, "[REDACTED]");
    let escaped = serde_json::to_string(key).unwrap_or_default();
    let escaped = escaped
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(key);
    plain.replace(escaped, "[REDACTED]").into_bytes()
}
