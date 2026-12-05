//! 保留上游错误事实与本地来源，敏感凭据不得进入运维正文

use gateway_core::{
    error::{
        ClientVisibleUpstreamError, ClientVisibleUpstreamResponse, GatewayError,
        OpaqueUpstreamValue, ProviderError, ProviderErrorKind as Kind, RawUpstreamError,
    },
    upstream::{UpstreamFailureFields, UpstreamSendState},
};
use reqwest::{Response, StatusCode};
use serde_json::Value;
use std::time::{Duration, SystemTime};

const MAX_ERROR_BYTES: usize = 64 * 1024;
pub(crate) fn unsent(kind: Kind) -> ProviderError {
    ProviderError::new(kind, UpstreamSendState::NotSent)
}
pub(crate) fn sent(kind: Kind) -> ProviderError {
    ProviderError::new(kind, UpstreamSendState::Sent)
}
pub(super) fn network(error: reqwest::Error) -> ProviderError {
    let kind = if error.is_timeout() {
        Kind::Timeout
    } else {
        Kind::Transport
    };
    let state = if error.is_connect() {
        UpstreamSendState::NotSent
    } else {
        UpstreamSendState::Ambiguous
    };
    ProviderError::new(kind, state).with_source(error.without_url())
}
fn status_kind(status: StatusCode) -> Kind {
    match status {
        StatusCode::UNAUTHORIZED => Kind::Unauthorized,
        StatusCode::FORBIDDEN => Kind::PermissionDenied,
        StatusCode::TOO_MANY_REQUESTS => Kind::RateLimited,
        StatusCode::REQUEST_TIMEOUT | StatusCode::GATEWAY_TIMEOUT => Kind::Timeout,
        StatusCode::PAYLOAD_TOO_LARGE => Kind::MessageTooBig,
        s if s.is_server_error() => Kind::Unavailable,
        s if s.is_client_error() => Kind::InvalidRequest,
        _ => Kind::Protocol,
    }
}
pub(super) fn body_error(status: Option<u16>, body: &str, token: &str) -> ProviderError {
    let document = serde_json::from_str::<Value>(body).ok();
    let failure = document.as_ref().and_then(google_error);
    let info = failure.and_then(error_info);
    let status = status
        .filter(|code| (400..=599).contains(code))
        .or_else(|| failure.and_then(rpc_status));
    let fields = UpstreamFailureFields {
        status,
        code: None,
        error_type: None,
        message: None,
    };
    let mut kind = status
        .and_then(|code| StatusCode::from_u16(code).ok())
        .map_or(Kind::Unavailable, status_kind);
    if matches!(status, Some(429 | 503)) {
        match info.and_then(|info| info["reason"].as_str()) {
            Some("MODEL_CAPACITY_EXHAUSTED") if status == Some(503) => {
                kind = Kind::UpstreamCapacityUnavailable
            }
            Some(
                "QUOTA_EXHAUSTED"
                | "QUOTA_ENDPOINT_EXHAUSTED"
                | "QUOTA_PRODUCT_EXHAUSTED"
                | "QUOTA_RECIPE_EXHAUSTED",
            ) if status == Some(429) => kind = Kind::QuotaExhausted,
            _ => {}
        }
    }
    let mut error = sent(kind).with_upstream_failure_fields(fields);
    if let Some(status) = status {
        error = error.with_status(status);
    }
    let quota_delay = info
        .filter(|_| kind == Kind::QuotaExhausted)
        .and_then(quota_reset_after);
    if let Some(delay) = failure.and_then(retry_info).max(quota_delay) {
        error = error.with_retry_after(delay);
    }
    attach_body(error, body, token, failure, info)
}
fn attach_body(
    mut error: ProviderError,
    body: &str,
    token: &str,
    failure: Option<&Value>,
    info: Option<&Value>,
) -> ProviderError {
    if !token.is_empty() && body.contains(token) {
        return error.redact_sensitive_context(body);
    }
    if body.is_empty() {
        return error;
    }
    if let Some(failure) = failure {
        let code = info
            .and_then(|info| info["reason"].as_str())
            .map(str::to_owned)
            .or_else(|| failure["code"].as_u64().map(|code| code.to_string()));
        let status = error.upstream_status();
        error = error.with_upstream_failure_fields(UpstreamFailureFields {
            status,
            code: code.clone(),
            error_type: failure["status"].as_str().map(str::to_owned),
            message: failure["message"].as_str().map(str::to_owned),
        });
        if let Some(code) = code {
            error = error.with_upstream_code(OpaqueUpstreamValue::new(code));
        }
        if account_rejection(&error).is_some()
            || (error.upstream_status() == Some(403)
                && error
                    .upstream_code()
                    .is_some_and(|code| request_rejection(code.as_str())))
        {
            error = error.with_retry_prohibited();
        }
    }
    let end = body.floor_char_boundary(MAX_ERROR_BYTES.min(body.len()));
    let text = if end < body.len() {
        format!("{}\n[truncated]", &body[..end])
    } else {
        body.to_owned()
    };
    error.with_raw_upstream_error(RawUpstreamError::new(text))
}

/// 连接测试只取 Google 的错误字段，验证链接和其他 metadata 留在受控详情中
pub(crate) fn connection_test_error(error: ProviderError, token: &str) -> ProviderError {
    let Some(document) = error
        .raw_upstream_error()
        .and_then(|raw| serde_json::from_str::<Value>(raw.as_str()).ok())
    else {
        return error;
    };
    let Some(failure) = google_error(&document) else {
        return error;
    };
    let info = error_info(failure);
    let safe_text = |value: &Value| {
        value
            .as_str()
            .filter(|s| {
                !s.trim().is_empty()
                    && !s.contains("://")
                    && (token.is_empty() || !s.contains(token))
            })
            .map(str::to_owned)
    };
    let code = info.and_then(|detail| safe_text(&detail["reason"]));
    let error_type = safe_text(&failure["status"]);
    let message = info
        .and_then(|detail| safe_text(&detail["metadata"]["validation_error_message"]))
        .or_else(|| safe_text(&failure["message"]));
    if code.is_none() && error_type.is_none() && message.is_none() {
        return error;
    }
    let message = message.unwrap_or_else(|| {
        GatewayError::from_provider(&error)
            .safe_message()
            .to_owned()
    });
    error.with_client_visible_upstream_error(ClientVisibleUpstreamError::new(
        message, code, error_type,
    ))
}

pub(super) fn google_error(document: &Value) -> Option<&Value> {
    document
        .get("error")
        .or_else(|| document.pointer("/response/error"))
}

fn error_info(error: &Value) -> Option<&Value> {
    error
        .get("details")?
        .as_array()?
        .iter()
        .filter(|detail| {
            detail["@type"] == "type.googleapis.com/google.rpc.ErrorInfo"
                && detail["reason"]
                    .as_str()
                    .is_some_and(|reason| !reason.is_empty())
        })
        .max_by_key(|detail| {
            let reason = detail["reason"].as_str().unwrap_or_default();
            match account_rejection_reason(reason) {
                Some(AccountRejection::Banned) => 4,
                Some(AccountRejection::VerificationRequired) => 3,
                None if request_rejection(reason) => 2,
                None => 1,
            }
        })
}

#[derive(Clone, Copy)]
pub(crate) enum AccountRejection {
    VerificationRequired,
    Banned,
}

pub(crate) fn account_rejection(error: &ProviderError) -> Option<AccountRejection> {
    if error.send_state() != UpstreamSendState::Sent || error.upstream_status() != Some(403) {
        return None;
    }
    account_rejection_reason(error.upstream_code()?.as_str())
}

fn account_rejection_reason(reason: &str) -> Option<AccountRejection> {
    match reason {
        "VALIDATION_REQUIRED" => Some(AccountRejection::VerificationRequired),
        "TOS_VIOLATION"
        | "WORKSPACE_TOS_VIOLATION_CONTACT_SUPPORT"
        | "ACCOUNT_SUSPENDED"
        | "ACCOUNT_DISABLED"
        | "USER_SUSPENDED"
        | "USER_DISABLED" => Some(AccountRejection::Banned),
        _ => None,
    }
}

fn request_rejection(reason: &str) -> bool {
    matches!(
        reason,
        "AI_POLICY_REQUIRED"
            | "AI_POLICY_SOFT_BLOCK_BANNER"
            | "AI_POLICY_SOFT_BLOCK_CLI"
            | "UNSUPPORTED_CLIENT"
    )
}

fn rpc_status(error: &Value) -> Option<u16> {
    let code = error["code"].as_u64();
    if let Some(code @ 400..=599) = code {
        return u16::try_from(code).ok();
    }
    match error["status"].as_str() {
        Some("INVALID_ARGUMENT" | "FAILED_PRECONDITION" | "OUT_OF_RANGE") => Some(400),
        Some("UNAUTHENTICATED") => Some(401),
        Some("PERMISSION_DENIED") => Some(403),
        Some("NOT_FOUND") => Some(404),
        Some("ALREADY_EXISTS" | "ABORTED") => Some(409),
        Some("RESOURCE_EXHAUSTED") => Some(429),
        Some("CANCELLED") => Some(499),
        Some("UNKNOWN" | "INTERNAL" | "DATA_LOSS") => Some(500),
        Some("UNIMPLEMENTED") => Some(501),
        Some("UNAVAILABLE") => Some(503),
        Some("DEADLINE_EXCEEDED") => Some(504),
        _ => match code {
            Some(1) => Some(499),
            Some(2 | 13 | 15) => Some(500),
            Some(3 | 9 | 11) => Some(400),
            Some(4) => Some(504),
            Some(5) => Some(404),
            Some(6 | 10) => Some(409),
            Some(7) => Some(403),
            Some(8) => Some(429),
            Some(12) => Some(501),
            Some(14) => Some(503),
            Some(16) => Some(401),
            _ => None,
        },
    }
}

/// 模型客户端只收到协议字段，账号验证链接和其他 metadata 留在受控诊断中
pub(crate) fn client_error(error: ProviderError, token: &str, native: bool) -> ProviderError {
    let error = connection_test_error(error, token);
    let Some(status) = error
        .upstream_status()
        .filter(|status| (400..=599).contains(status))
    else {
        return error;
    };
    let gateway = GatewayError::from_provider(&error);
    let detail = error.client_visible_upstream_error();
    let message = detail.map_or(gateway.safe_message(), ClientVisibleUpstreamError::message);
    let code = detail.and_then(ClientVisibleUpstreamError::code);
    let body = if native {
        let rpc = match status {
            400 | 413 | 422 => "INVALID_ARGUMENT",
            401 => "UNAUTHENTICATED",
            403 => "PERMISSION_DENIED",
            404 => "NOT_FOUND",
            408 | 504 => "DEADLINE_EXCEEDED",
            409 => "ABORTED",
            429 => "RESOURCE_EXHAUSTED",
            499 => "CANCELLED",
            501 => "UNIMPLEMENTED",
            502 | 503 => "UNAVAILABLE",
            _ => "INTERNAL",
        };
        let mut body = serde_json::json!({"error":{"code":status,"status":rpc,"message":message}});
        if let Some(kind) = detail.and_then(ClientVisibleUpstreamError::error_type) {
            body["error"]["status"] = Value::String(kind.into());
        }
        if let Some(code) = code {
            body["error"]["details"] = serde_json::json!([{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":code}]);
        }
        if let Some(delay) = error.retry_after() {
            let detail = serde_json::json!({"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":format!("{}.{:09}s", delay.as_secs(), delay.subsec_nanos())});
            let details = body["error"].as_object_mut().and_then(|error| {
                error
                    .entry("details")
                    .or_insert_with(|| serde_json::json!([]))
                    .as_array_mut()
            });
            if let Some(details) = details {
                details.push(detail);
            }
        }
        body
    } else {
        serde_json::json!({"error":{"message":message,"type":detail.and_then(ClientVisibleUpstreamError::error_type).unwrap_or("upstream_error"),"code":code}})
    };
    let mut response = ClientVisibleUpstreamResponse::new(
        status,
        Some(b"application/json".to_vec()),
        body.to_string().into(),
    );
    if let Some(delay) = error.retry_after() {
        let seconds = delay
            .as_secs()
            .saturating_add(u64::from(delay.subsec_nanos() != 0));
        response = response.with_headers(vec![gateway_core::event::ProviderResponseHeader::new(
            "retry-after",
            seconds.to_string().into(),
        )]);
    }
    let error = error.with_client_visible_upstream_response(response);
    if native
        && let Ok(wire) = gateway_core::event::ProtocolWireEvent::json(
            gateway_protocol::genai::GENAI_PROTOCOL,
            None,
            body,
        )
    {
        return error
            .with_atomic_client_events(vec![gateway_core::event::ProviderEvent::wire(wire)]);
    }
    error
}

fn google_error_detail<'a>(error: &'a Value, kind: &str) -> Option<&'a Value> {
    error
        .get("details")?
        .as_array()?
        .iter()
        .find(|detail| detail["@type"] == kind)
}

fn retry_info(failure: &Value) -> Option<Duration> {
    let detail = google_error_detail(failure, "type.googleapis.com/google.rpc.RetryInfo")?;
    let delay = detail.get("retryDelay")?.as_str()?.strip_suffix('s')?;
    let (seconds, fraction) = delay.split_once('.').unwrap_or((delay, ""));
    if seconds.is_empty()
        || !seconds.bytes().all(|byte| byte.is_ascii_digit())
        || fraction.len() > 9
        || !fraction.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let nanos = if fraction.is_empty() {
        0
    } else {
        fraction
            .parse::<u32>()
            .ok()?
            .checked_mul(10_u32.pow(9 - u32::try_from(fraction.len()).ok()?))?
    };
    Some(Duration::new(seconds.parse().ok()?, nanos))
}

/// Cloud Code 在 ErrorInfo 中给出 RFC3339 重置时刻或带时分秒单位的延迟
fn quota_reset_after(info: &Value) -> Option<Duration> {
    let metadata = &info["metadata"];
    let reset = metadata["quotaResetTimeStamp"]
        .as_str()
        .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
        .map(|reset| {
            SystemTime::from(reset)
                .duration_since(SystemTime::now())
                .unwrap_or_default()
        });
    reset.max(
        metadata["quotaResetDelay"]
            .as_str()
            .and_then(quota_reset_delay),
    )
}

fn quota_reset_delay(mut value: &str) -> Option<Duration> {
    if value.is_empty() {
        return None;
    }
    let mut delay = Duration::ZERO;
    while !value.is_empty() {
        let end = value.find(|c: char| !(c.is_ascii_digit() || c == '.'))?;
        let amount = value[..end].parse::<f64>().ok()?;
        let (unit, scale) = [
            ("ms", 1e-3),
            ("µs", 1e-6),
            ("ns", 1e-9),
            ("h", 3600.0),
            ("m", 60.0),
            ("s", 1.0),
        ]
        .into_iter()
        .find(|(unit, _)| value[end..].starts_with(unit))?;
        delay = delay.checked_add(Duration::try_from_secs_f64(amount * scale).ok()?)?;
        value = &value[end + unit.len()..];
    }
    Some(delay)
}

fn retry_after(value: &str) -> Option<Duration> {
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let until: SystemTime = chrono::DateTime::parse_from_rfc2822(value).ok()?.into();
    Some(until.duration_since(SystemTime::now()).unwrap_or_default())
}
pub(super) async fn successful(
    mut response: Response,
    token: &str,
) -> Result<Response, ProviderError> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let retry_after = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(retry_after);
    let mut body = Vec::new();
    let mut truncated = false;
    let read = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(chunk) = response.chunk().await? {
            let remaining = MAX_ERROR_BYTES.saturating_sub(body.len());
            body.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
            if chunk.len() > remaining {
                truncated = true;
                break;
            }
        }
        Ok::<_, reqwest::Error>(())
    })
    .await;
    let text = String::from_utf8_lossy(&body).into_owned();
    let mut error = body_error(
        Some(status.as_u16()),
        if truncated { "" } else { &text },
        token,
    );
    if let Some(delay) = retry_after {
        let delay = error
            .retry_after()
            .map_or(delay, |current| current.max(delay));
        error = error.with_retry_after(delay);
    }
    match read {
        Ok(Ok(())) => {}
        Ok(Err(source)) => error = error.with_source(source.without_url()),
        Err(source) => error = error.with_source(source),
    }
    if truncated {
        return Err(error.redact_sensitive_context(&text));
    }
    Err(error)
}
