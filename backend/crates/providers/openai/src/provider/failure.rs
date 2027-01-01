//! OpenAI 选号、请求与上游失败的分类、恢复决策与错误映射

use super::*;
use crate::transport::protocol::responses::is_replaceable_response_prelude;
use gateway_core::error::{ProxyConnectionHint, RetryAfterLimitPolicy, TransientRetryPolicy};
use gateway_core::provider_ports::{ProviderCooldownScope, ProviderScopedCooldown};
use gateway_protocol::http::preferred_response_request_id;

/// OpenAI 失败对 Smart 账号分数的结构化 reason 闭集
///
/// 原始上游 code 优先；code 缺失时才读取结构化客户端错误的 code/type
/// 新增错误、裸 HTTP 状态和内部错误 kind 默认都不会进入该闭集
/// 容量拒绝影响短期调度健康度，但不证明账号凭据或额度失效
const OPENAI_ACCOUNT_SCORE_FAILURE_REASONS: &[&str] = &[
    "server_is_overloaded",
    "slow_down",
    "rate_limit_exceeded",
    "rate_limit_error",
    "server_error",
    "service_unavailable_error",
    "overloaded_error",
];

fn is_openai_account_score_failure_reason(value: &str) -> bool {
    let value = value.trim();
    OPENAI_ACCOUNT_SCORE_FAILURE_REASONS
        .iter()
        .any(|reason| value.eq_ignore_ascii_case(reason))
}

fn openai_account_score_failure_reason(error: &ProviderError) -> Option<&str> {
    if let Some(code) = error.upstream_code() {
        return Some(code.as_str());
    }
    let upstream = error.client_visible_upstream_error()?;
    upstream.code().or_else(|| upstream.error_type())
}

/// 返回该 OpenAI 失败是否属于 Smart 账号计分闭集
#[doc(hidden)]
pub fn openai_failure_affects_account_score(error: &ProviderError) -> bool {
    openai_account_score_failure_reason(error).is_some_and(is_openai_account_score_failure_reason)
}

pub(super) enum ModelCooldown {
    Unsupported,
    RateLimited(std::time::SystemTime),
}

impl ModelCooldown {
    fn for_account(
        &self,
        account: &ProviderAccount,
        model: &UpstreamModelId,
    ) -> ProviderScopedCooldown {
        let (until, rate_limit) = match self {
            Self::Unsupported => (
                std::time::SystemTime::now() + Duration::from_secs(30 * 60),
                None,
            ),
            Self::RateLimited(until) => (*until, Some(*until)),
        };
        ProviderScopedCooldown::new(
            account.id().clone(),
            account.revision(),
            ProviderCooldownScope::upstream_model(model.clone()),
            until,
        )
        .with_rate_limited_until(rate_limit)
    }
}

pub(super) struct MappedProviderFailure {
    pub(super) error: ProviderError,
    pub(super) websocket_transport_retryable: bool,
    /// 仅限制后续请求重新使用 WS 的时间，不改变本轮连接寿命拒绝的重试语义
    websocket_cooldown_hint: Option<Duration>,
    pub(super) account_failure: Option<CodexAccountFailure>,
    /// 原始上游错误描述，仅在凭据错误状态下持久化
    pub(super) error_message: Option<String>,
    pub(super) cyber_policy_failure: bool,
    pub(super) model_cooldown: Option<ModelCooldown>,
    pub(super) set_cookie_headers: Vec<String>,
    pub(super) response_origin: Option<Url>,
    pub(super) rate_limit_headers: Vec<(String, String)>,
    pub(super) headers_observed_at: Option<std::time::SystemTime>,
    pub(super) observation: Option<ProviderResponseObservation>,
    pub(super) capture_response_cookies: bool,
}

impl MappedProviderFailure {
    pub(super) fn plain(error: ProviderError) -> Self {
        Self {
            error,
            websocket_transport_retryable: false,
            websocket_cooldown_hint: None,
            account_failure: None,
            error_message: None,
            cyber_policy_failure: false,
            model_cooldown: None,
            set_cookie_headers: Vec::new(),
            response_origin: None,
            rate_limit_headers: Vec::new(),
            headers_observed_at: None,
            observation: None,
            capture_response_cookies: false,
        }
    }
}

/// 正常事件立即交付，只记录后续失败能否请求重放
/// 可替换前导不关闭窗口；实际输出、终态和未知事件使边界单向推进
pub(super) struct ClientEventDelivery {
    replay_closed: bool,
    replayable_prelude: bool,
}

impl ClientEventDelivery {
    pub(super) fn new(replayable_prelude: bool) -> Self {
        Self {
            replay_closed: false,
            replayable_prelude,
        }
    }

    pub(super) fn forward(
        &mut self,
        incoming: Vec<ProviderEvent>,
        timing_signals: ResponseEventSignals,
        completed: bool,
    ) -> Vec<ProviderEvent> {
        if self.replay_closed || incoming.is_empty() {
            return incoming;
        }
        if timing_signals.semantic_output
            || completed
            || !self.replayable_prelude
            || !incoming.iter().all(is_replaceable_prelude)
        {
            return self.commit(incoming);
        }
        incoming
            .into_iter()
            .map(ProviderEvent::with_replayable_prelude)
            .collect()
    }

    pub(super) fn commit(&mut self, incoming: Vec<ProviderEvent>) -> Vec<ProviderEvent> {
        self.replay_closed = true;
        incoming
    }

    pub(super) const fn replay_closed(&self) -> bool {
        self.replay_closed
    }
}

fn is_replaceable_prelude(event: &ProviderEvent) -> bool {
    event
        .wire_event()
        .is_some_and(|wire| match wire.event_type() {
            Some(event_type) => is_replaceable_response_prelude(event_type, wire.data()),
            // 上游 SSE 注释也即时透传，但不能把传输心跳当作业务交付
            None => wire.raw_sse_frame().is_some_and(|frame| {
                std::str::from_utf8(frame).is_ok_and(|text| {
                    text.lines()
                        .all(|line| line.is_empty() || line.starts_with(':'))
                })
            }),
        })
}

fn responses_websocket_error<'a>(
    events: &'a [ProviderEvent],
    context: &AttemptContext,
) -> Option<&'a serde_json::Map<String, Value>> {
    let [event] = events else { return None };
    let wire = event.wire_event()?;
    if context.client_transport() != gateway_core::engine::execution::ClientTransport::HttpSse
        || context.endpoint() != gateway_protocol::openai::RESPONSES_PATH
        || wire.raw_websocket_message().is_none()
        || wire.event_type() != Some("error")
    {
        return None;
    }
    wire.data().get("error")?.as_object()
}

/// 仅在实际缩短过本轮输入且上游明确拒绝该参数时，才有完整输入可用于恢复
pub(super) fn automatic_continuation_retry(
    events: &[ProviderEvent],
    context: &AttemptContext,
    websocket_retry_count: u32,
) -> Option<NonZeroU32> {
    let detail = responses_websocket_error(events, context)?;
    if detail.get("param")?.as_str()? != "previous_response_id"
        || detail.get("code")?.as_str()? != "unsupported_persisted_item_context"
        || context.history_unavailable()
    {
        return None;
    }
    NonZeroU32::new(websocket_retry_count.checked_add(1)?)
}

/// WS 拒绝请求时也保留原始 error 对象，供原生 Responses 在 HTTP 首字节前交付
pub(super) fn with_atomic_failure_events(
    mut error: ProviderError,
    events: Vec<ProviderEvent>,
    context: &AttemptContext,
) -> ProviderError {
    if error.kind() == ProviderErrorKind::InvalidRequest
        && error.upstream_status() == Some(400)
        && (error.retry_is_prohibited()
            || error.continuation_failure() == Some(ContinuationFailure::HistoryUnavailable))
        && let Some(detail) = responses_websocket_error(&events, context)
    {
        error = error.with_client_visible_upstream_response(ClientVisibleUpstreamResponse::new(
            400,
            Some(b"application/json".to_vec()),
            Bytes::from(json!({ "error": detail }).to_string()),
        ));
    }
    error.with_atomic_client_events(events)
}

#[derive(Clone, Copy)]
pub(super) enum ReplayBoundary {
    BeforeSemanticOutput,
    AfterSemanticOutput,
}

impl ReplayBoundary {
    pub(super) const fn from_semantic_output(semantic_output_seen: bool) -> Self {
        if semantic_output_seen {
            Self::AfterSemanticOutput
        } else {
            Self::BeforeSemanticOutput
        }
    }

    pub(super) const fn permits_provider_proof(self) -> bool {
        matches!(self, Self::BeforeSemanticOutput)
    }
}

pub(super) struct OpenAiFailureContext<'a> {
    pub(super) lease: &'a crate::credential::CodexCredentialLease,
    pub(super) client: &'a CodexBackendClient,
    pub(super) selector: &'a CodexCredentialSelector,
    pub(super) quota: &'a Arc<CodexCredentialQuotaService>,
    pub(super) response_origin: &'a Url,
    pub(super) cyber_policy_scope: Option<&'a CodexCyberPolicyScope>,
    pub(super) allows_account_state_mutation: bool,
    pub(super) image_endpoint: bool,
    pub(super) upstream_model: Option<&'a UpstreamModelId>,
}

#[derive(Clone, Copy)]
pub(super) struct UpstreamErrorLogContext<'a> {
    request_id: &'a str,
    account_id: &'a str,
    attempt_index: u32,
    websocket_connection_id: Option<Uuid>,
}

impl<'a> UpstreamErrorLogContext<'a> {
    pub(super) fn new(
        context: &'a AttemptContext,
        account: &'a ProviderAccount,
        websocket_connection_id: Option<Uuid>,
    ) -> Self {
        Self {
            request_id: context.request_id().as_str(),
            account_id: account.id().as_str(),
            attempt_index: context.attempt_index().get(),
            websocket_connection_id,
        }
    }

    fn with_websocket_connection_id(mut self, connection_id: Option<Uuid>) -> Self {
        self.websocket_connection_id = self.websocket_connection_id.or(connection_id);
        self
    }
}

pub(super) fn log_client_upstream_error(
    context: UpstreamErrorLogContext<'_>,
    error: &CodexClientError,
) {
    match error {
        CodexClientError::Upstream {
            status,
            body,
            transport,
            ..
        } => log_upstream_error_summary(
            context,
            *transport,
            "http_error_response",
            Some(status.as_u16()),
            None,
            None,
            body,
        ),
        CodexClientError::WebSocket(CodexWebSocketExchangeError::Upstream(upstream)) => {
            log_upstream_error_summary(
                context,
                CodexBackendTransport::WebSocket,
                "websocket_opening_response",
                Some(upstream.status_code),
                None,
                None,
                &upstream.body,
            );
        }
        CodexClientError::WebSocket(error) => {
            let Some(close) = error.close_before_terminal() else {
                return;
            };
            let context = context.with_websocket_connection_id(close.connection_id());
            let websocket_connection_id = context
                .websocket_connection_id
                .map(|connection_id| connection_id.to_string())
                .unwrap_or_default();
            let close_reason_bytes = close.reason().map_or(0, str::len);
            tracing::debug!(
                request_id = %context.request_id,
                account_id = %context.account_id,
                attempt_index = context.attempt_index,
                websocket_connection_id,
                upstream_transport = WEBSOCKET_TRANSPORT,
                upstream_error_kind = "websocket_close",
                upstream_close_code = close.code().unwrap_or_default(),
                upstream_close_code_present = close.code().is_some(),
                upstream_last_event_type = close.last_event_type().unwrap_or_default(),
                upstream_last_event_type_present = close.last_event_type().is_some(),
                upstream_terminal_seen = false,
                upstream_close_reason_bytes = close_reason_bytes,
                upstream_close_reason_present = close.reason().is_some(),
                upstream_error_raw_present = close.reason().is_some(),
                "OpenAI upstream WebSocket closed before terminal event"
            );
        }
        _ => {}
    }
}

pub(super) fn log_canonical_upstream_error(
    context: UpstreamErrorLogContext<'_>,
    transport: CodexBackendTransport,
    error: &CodexCanonicalError,
) {
    let CodexCanonicalError::Upstream(failure) = error else {
        return;
    };
    log_upstream_error_summary(
        context,
        transport,
        "responses_error_event",
        failure.explicit_status_code,
        failure.upstream_code.as_deref(),
        failure.upstream_type.as_deref(),
        failure.raw_body(),
    );
}

pub(super) fn log_upstream_error_summary(
    context: UpstreamErrorLogContext<'_>,
    transport: CodexBackendTransport,
    error_kind: &'static str,
    status_code: Option<u16>,
    upstream_code: Option<&str>,
    upstream_type: Option<&str>,
    upstream_error_raw: &str,
) {
    let websocket_connection_id = context
        .websocket_connection_id
        .map(|connection_id| connection_id.to_string())
        .unwrap_or_default();
    tracing::debug!(
        request_id = %context.request_id,
        account_id = %context.account_id,
        attempt_index = context.attempt_index,
        websocket_connection_id,
        upstream_transport = actual_transport_name(transport),
        upstream_error_kind = error_kind,
        upstream_status_code = status_code.unwrap_or_default(),
        upstream_status_code_present = status_code.is_some(),
        upstream_error_code_present = upstream_code.is_some(),
        upstream_error_type_present = upstream_type.is_some(),
        upstream_error_raw_bytes = upstream_error_raw.len(),
        "OpenAI upstream returned an error payload"
    );
}

pub(super) async fn apply_failure(
    context: &OpenAiFailureContext<'_>,
    account: &ProviderAccount,
    failure: &MappedProviderFailure,
) {
    if !context.allows_account_state_mutation {
        return;
    }
    synchronize_passive_quota_headers(
        context.quota,
        context.lease,
        account,
        &failure.rate_limit_headers,
        failure.headers_observed_at,
        context.image_endpoint,
        false,
    )
    .await;
    if let Some(model_cooldown) = &failure.model_cooldown
        && let Some(model) = context.upstream_model
        && let Err(error) = context
            .selector
            .record_model_cooldown(model_cooldown.for_account(account, model))
            .await
    {
        tracing::warn!(account_id = %account.id(), error = %error,
            "Failed to persist OpenAI model availability cooldown");
    }
    let needs_authoritative_quota_refresh = matches!(
        failure.account_failure,
        Some(
            CodexAccountFailure::QuotaExhausted
                | CodexAccountFailure::SpendLimitExceeded
                | CodexAccountFailure::UsageLimitExhausted { .. }
        )
    );
    if failure.cyber_policy_failure {
        context
            .selector
            .record_cyber_policy_failure(context.cyber_policy_scope, account)
            .await;
    }
    if let Some(account_failure) = failure.account_failure {
        context
            .client
            .evict_websocket_account(account.id().as_str())
            .await;
        if let Err(error) = context
            .selector
            .record_failure(
                account,
                context.lease.authentication(),
                context.lease.cloudflare_cookies(),
                account_failure,
                failure.error_message.clone(),
            )
            .await
        {
            tracing::warn!(
                account_id = %account.id(),
                error = %error,
                "Failed to persist OpenAI account failure state"
            );
        }
    }
    if needs_authoritative_quota_refresh {
        schedule_authoritative_quota_refresh_after_failure(context.quota, account);
    }
    if failure.capture_response_cookies
        && !failure.set_cookie_headers.is_empty()
        && let Err(error) = context
            .selector
            .capture_response_cookies(
                account,
                context.lease.cloudflare_cookies(),
                failure
                    .response_origin
                    .as_ref()
                    .unwrap_or(context.response_origin),
                &failure.set_cookie_headers,
            )
            .await
    {
        match error {
            // 失败响应同样受版本保护，不能重放旧 Cookie 覆盖较新的凭据
            CredentialSelectionError::RevisionConflict(_) => {
                tracing::debug!(
                    account_id = %account.id(),
                    credential_revision = account.revision().get(),
                    "Skipped OpenAI response cookies after credential revision changed"
                );
            }
            error => {
                tracing::warn!(
                    account_id = %account.id(),
                    credential_revision = account.revision().get(),
                    error = %error,
                    "Failed to persist OpenAI response cookies"
                );
            }
        }
    }
    // 探测只验证恢复，不能把探测自身的单请求并发当作业务负载证据
}

pub(super) fn schedule_authoritative_quota_refresh_after_failure(
    quota: &Arc<CodexCredentialQuotaService>,
    account: &ProviderAccount,
) {
    if !account.auto_use_quota_credits() {
        return;
    }
    // 限额错误可以确认账号状态，但 Responses 事件中的 used_percent 可能仍停在上一结算点
    // 后台查询可为后续请求确认点数，但不阻塞或重放原始请求
    // 随机等待 1–3 秒让上游结算再查询，避免多账号同时受限时补查完全同步；
    // 仍保持单次语义（一次 sleep + 一次查询），5 秒仅限制实际查询自身
    let quota = Arc::clone(quota);
    let account_id = account.id().clone();
    drop(tokio::spawn(async move {
        tokio::time::sleep(crate::jitter::quota_failure_refresh_delay(
            crate::jitter::random_u64(),
        ))
        .await;
        match tokio::time::timeout(
            QUOTA_FAILURE_REFRESH_TIMEOUT,
            quota.refresh_account_after_failure(&account_id),
        )
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                tracing::warn!(
                    account_id = %account_id,
                    error = %error,
                    "OpenAI authoritative quota synchronization after quota rejection failed"
                );
            }
            Err(_) => {
                tracing::warn!(
                    account_id = %account_id,
                    timeout_ms = QUOTA_FAILURE_REFRESH_TIMEOUT.as_millis(),
                    "OpenAI authoritative quota synchronization after quota rejection timed out"
                );
            }
        }
    }));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WebSocketFailurePolicy {
    Budgeted,
    TransientConnect,
    ImmediateFallback,
}

pub(super) struct WebSocketRecoveryContext<'a> {
    pub(super) policy: WebSocketFailurePolicy,
    pub(super) replay_boundary: ReplayBoundary,
    pub(super) requirement: TransportRequirement,
    pub(super) retry_count: u32,
    pub(super) max_retries: u32,
    pub(super) request_id: &'a str,
    pub(super) attempt_index: u32,
    pub(super) account_id: &'a str,
    pub(super) session_transport_key: Option<&'a ProviderSessionAffinityKey>,
    pub(super) session_transport_key_hash: Option<&'a str>,
    pub(super) session_transport_recovery: &'a CodexSessionTransportRecovery,
}

pub(super) fn websocket_client_failure_policy(
    error: &CodexClientError,
) -> Option<WebSocketFailurePolicy> {
    match error {
        CodexClientError::Upstream {
            status,
            transport: CodexBackendTransport::WebSocket,
            ..
        } if *status == reqwest::StatusCode::UPGRADE_REQUIRED => {
            Some(WebSocketFailurePolicy::ImmediateFallback)
        }
        CodexClientError::WebSocket(error) if transient_websocket_connect(error) => {
            Some(WebSocketFailurePolicy::TransientConnect)
        }
        CodexClientError::WebSocket(error)
            if !matches!(
                error.classified(),
                CodexWebSocketExchangeError::InvalidRequest(_)
                    | CodexWebSocketExchangeError::ContinuationUnavailable { .. }
                    | CodexWebSocketExchangeError::OriginCircuitOpen
                    | CodexWebSocketExchangeError::OriginHalfOpenBusy
            ) =>
        {
            Some(WebSocketFailurePolicy::Budgeted)
        }
        _ => None,
    }
}

fn transient_websocket_connect(error: &CodexWebSocketExchangeError) -> bool {
    match error.classified() {
        CodexWebSocketExchangeError::ConnectTimeout { .. } => true,
        CodexWebSocketExchangeError::Connect {
            source: tungstenite::Error::Io(io),
            ..
        } => transient_connect_io(io),
        _ => false,
    }
}

fn transient_connect_io(io: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    matches!(
        io.kind(),
        ErrorKind::ConnectionRefused
            | ErrorKind::NetworkUnreachable
            | ErrorKind::HostUnreachable
            | ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::BrokenPipe
            | ErrorKind::UnexpectedEof
            | ErrorKind::TimedOut
    )
}

pub(super) fn apply_websocket_recovery_policy(
    failure: &mut MappedProviderFailure,
    context: WebSocketRecoveryContext<'_>,
) {
    // 明确禁止重试，或上游拒绝继续使用当前账号时，不能改写成同账号传输恢复
    if failure.error.retry_is_prohibited() || failure.error.same_account_retry_blocked() {
        return;
    }
    // 明确账号拒绝走已有换号路径，业务瞬态失败走请求内退避，不消耗 WS 传输预算
    if matches!(failure.model_cooldown, Some(ModelCooldown::Unsupported))
        || (failure.error.replay_is_safe()
            && (failure.account_failure.is_some()
                || matches!(
                    failure.error.pre_delivery_retry(),
                    Some(gateway_core::error::PreDeliveryRetry::SameAccountTransientRetry { .. })
                )))
    {
        tracing::warn!(
            request_id = context.request_id,
            attempt_index = context.attempt_index,
            account_id = context.account_id,
            websocket_failure_kind = failure.error.kind().as_str(),
            websocket_failure_code = failure
                .error
                .diagnostic()
                .and_then(ProviderDiagnostic::code)
                .unwrap_or(""),
            upstream_status_code = failure.error.upstream_status().unwrap_or_default(),
            upstream_status_code_present = failure.error.upstream_status().is_some(),
            transport_requirement = context.requirement.as_str(),
            "OpenAI upstream WebSocket returned a business rejection; deferring to request retry"
        );
        return;
    }
    // close 1009 只拒绝当前请求，不代表会话的 WS 传输不可用
    let session_budget_exhausted = failure.error.kind() != ProviderErrorKind::MessageTooBig
        && context.session_transport_key.is_some_and(|key| {
            if context.policy == WebSocketFailurePolicy::ImmediateFallback {
                context.session_transport_recovery.disable_websocket(key);
                return true;
            }
            // 当前执行的重试预算和跨请求的连续失败预算，先耗尽的一方触发冷却
            let max_retries = if context.retry_count >= context.max_retries {
                0
            } else {
                context.max_retries
            };
            context.session_transport_recovery.record_websocket_failure(
                key,
                max_retries,
                failure
                    .error
                    .retry_after()
                    .max(failure.websocket_cooldown_hint),
            )
        });
    // 已交付响应只影响后续请求的会话传输选择，不能重放当前请求
    if matches!(context.replay_boundary, ReplayBoundary::AfterSemanticOutput) {
        return;
    }
    if matches!(
        context.requirement,
        TransportRequirement::ExactWebSocketContinuation | TransportRequirement::HttpRequired
    ) {
        return;
    }

    // 有效输出前，已发送或结果不明也允许按预算尽力恢复
    // 保留发送事实和 replay_is_safe 原值，重试意图不能伪装成上游未执行的证明
    // 传输恢复必须保持原账号可调度；最终 HTTP attempt 若仍失败，再按真实 HTTP
    // 结果更新账号健康度，避免中间 WS 错误把同账号钉选提前冷却掉
    failure.account_failure = None;
    let fallback_now = context.policy == WebSocketFailurePolicy::ImmediateFallback
        || context.retry_count >= context.max_retries
        || session_budget_exhausted;
    if fallback_now && !context.requirement.allows_pre_send_http_fallback() {
        return;
    }
    // 只为无续接依赖的新请求保留重选机会；是否重试 WS 或退回 HTTP 仍由协议预算决定
    if context.policy == WebSocketFailurePolicy::TransientConnect
        && context.requirement.allows_connection_restart()
    {
        failure.error.allow_connection_rotation();
    }
    if !fallback_now {
        let Some(retry_index) = context.retry_count.checked_add(1).and_then(NonZeroU32::new) else {
            return;
        };
        let delay = failure
            .error
            .retry_after()
            .unwrap_or_else(|| websocket_retry_backoff(retry_index));
        failure
            .error
            .set_pre_delivery_transport_retry(retry_index, delay);
        tracing::warn!(
            request_id = context.request_id,
            attempt_index = context.attempt_index,
            account_id = context.account_id,
            websocket_failure_kind = failure.error.kind().as_str(),
            websocket_failure_code = failure
                .error
                .diagnostic()
                .and_then(ProviderDiagnostic::code)
                .unwrap_or(""),
            upstream_status_code = failure.error.upstream_status().unwrap_or_default(),
            upstream_status_code_present = failure.error.upstream_status().is_some(),
            websocket_retry_count = retry_index.get(),
            websocket_max_retries = context.max_retries,
            websocket_retry_delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
            upstream_send_state = ?failure.error.send_state(),
            replay_proved_safe = failure.error.replay_is_safe(),
            transport_requirement = context.requirement.as_str(),
            "OpenAI upstream WebSocket failed; requesting transport retry"
        );
        return;
    }

    failure.error.set_pre_delivery_transport_fallback();
    tracing::warn!(
        request_id = context.request_id,
        attempt_index = context.attempt_index,
        account_id = context.account_id,
        websocket_failure_kind = failure.error.kind().as_str(),
        websocket_failure_code = failure
            .error
            .diagnostic()
            .and_then(ProviderDiagnostic::code)
            .unwrap_or(""),
        upstream_status_code = failure.error.upstream_status().unwrap_or_default(),
        upstream_status_code_present = failure.error.upstream_status().is_some(),
        websocket_retry_count = context.retry_count,
        websocket_max_retries = context.max_retries,
        websocket_fallback_reason = match context.policy {
            WebSocketFailurePolicy::Budgeted | WebSocketFailurePolicy::TransientConnect =>
                "retry_budget_exhausted",
            WebSocketFailurePolicy::ImmediateFallback => "upgrade_required",
        },
        session_affinity_present = context.session_transport_key.is_some(),
        session_transport_key_hash = context.session_transport_key_hash.unwrap_or(""),
        "OpenAI upstream WebSocket disabled for this session"
    );
}

pub(super) fn websocket_retry_backoff(retry_index: NonZeroU32) -> Duration {
    const INITIAL_DELAY_MS: u64 = 200;

    let shift = retry_index.get().saturating_sub(1).min(63);
    let base_ms = INITIAL_DELAY_MS.saturating_mul(1_u64.checked_shl(shift).unwrap_or(u64::MAX));
    let mut random = [0_u8; 2];
    let jitter_per_mille = if getrandom::fill(&mut random).is_ok() {
        900_u64 + u64::from(u16::from_le_bytes(random) % 200)
    } else {
        1_000
    };
    Duration::from_millis(base_ms.saturating_mul(jitter_per_mille) / 1_000)
}

pub(super) fn continuation_replay_required_error(reason: &'static str) -> ProviderError {
    continuation_replay_error(reason, UpstreamSendState::NotSent)
}

fn continuation_replay_error(reason: &'static str, send_state: UpstreamSendState) -> ProviderError {
    ProviderError::responses_replay_required(reason, send_state)
    .with_diagnostic(ProviderDiagnostic::new(
        "previous response is unavailable in the selected upstream scope; client replay is required",
    ))
    .with_client_visible_upstream_response(continuation_replay_response(Vec::new()))
}

/// 原生历史恢复由客户端携带完整输入创建新链；容量失败先交给 Core 决定是否迁移账号
/// 只投影客户端响应；真实上游分类、发送状态和错误正文继续用于隔离与记账
pub(super) fn continuation_recovery_error(
    mut error: ProviderError,
    has_previous_response: bool,
    replay_boundary: ReplayBoundary,
) -> ProviderError {
    if !has_previous_response
        || !error.replay_is_safe()
        || error.send_state() == UpstreamSendState::Ambiguous
        || !replay_boundary.permits_provider_proof()
    {
        return error;
    }

    if error.kind() == ProviderErrorKind::UpstreamCapacityUnavailable {
        return error.with_continuation_recovery_disposition(
            ContinuationRecoveryDisposition::ClientReplayRequired,
        );
    }
    if error.kind() != ProviderErrorKind::QuotaExhausted {
        return error;
    }

    let mut headers: Vec<ProviderResponseHeader> = error
        .client_visible_upstream_response()
        .map(|response| response.headers().to_vec())
        .unwrap_or_default();
    // 流内拒绝没有原始 HTTP 失败响应，仍需把该次失败的关联 ID 交给 HTTP 客户端
    if preferred_response_request_id(|name| {
        let header = headers
            .iter()
            .find(|header| header.name().eq_ignore_ascii_case(name))?;
        let value = reqwest::header::HeaderValue::from_bytes(header.value()).ok()?;
        value.to_str().ok()?;
        std::str::from_utf8(header.value()).ok()
    })
    .is_none()
        && let Some(request_id) = error.upstream_request_id()
    {
        headers.push(ProviderResponseHeader::new(
            "x-request-id",
            Bytes::copy_from_slice(request_id.as_str().as_bytes()),
        ));
    }
    // 丢弃仍未交付的前导与额度错误帧，避免原错误覆盖客户端恢复投影
    // 已交付的 Lite 前导不在此批次内，语义输出后的失败不进入此分支
    let events = error.take_atomic_client_events();
    error.extend_client_retry_headers(&mut headers, &events);
    error
        .with_continuation_failure(ContinuationFailure::HistoryUnavailable)
        .with_continuation_recovery_disposition(
            ContinuationRecoveryDisposition::ClientReplayRequired,
        )
        .with_continuation_unavailable_reason("quota_exhausted")
        .with_client_visible_upstream_error(
            ClientVisibleUpstreamError::previous_response_not_found(),
        )
        .with_client_visible_upstream_response(continuation_replay_response(headers))
}

fn continuation_replay_response(
    headers: Vec<ProviderResponseHeader>,
) -> ClientVisibleUpstreamResponse {
    let detail = ClientVisibleUpstreamError::previous_response_not_found();
    let body = json!({"error": {
        "message": detail.message(),
        "code": detail.code(),
        "type": detail.error_type(),
    }});
    ClientVisibleUpstreamResponse::new(
        reqwest::StatusCode::BAD_REQUEST.as_u16(),
        Some(b"application/json".to_vec()),
        Bytes::from(body.to_string()),
    )
    .with_headers(headers)
}

pub(super) fn map_request_error(error: CodexRequestEncodeError) -> ProviderError {
    let kind = match error {
        CodexRequestEncodeError::InvalidProtocolPayload => ProviderErrorKind::InvalidRequest,
    };
    provider_error(kind, UpstreamSendState::NotSent)
}

pub(super) fn map_selection_error(error: CredentialSelectionError) -> ProviderError {
    selection_failure(&error).with_source(error)
}

fn selection_failure(error: &CredentialSelectionError) -> ProviderError {
    let diagnostic_code = match error {
        CredentialSelectionError::InvalidCredential(_) => Some("account_credential_invalid"),
        CredentialSelectionError::RevisionConflict(_) => {
            Some("account_credential_revision_conflict")
        }
        CredentialSelectionError::Store(_) => Some("account_store_unavailable"),
        CredentialSelectionError::Coordinator(_) => Some("account_coordinator_unavailable"),
        CredentialSelectionError::PolicyFiltered => Some("account_policy_filtered"),
        _ => None,
    };
    // 这些变体只含固定文案，不格式化可能承载外部正文的其他错误
    let diagnostic = diagnostic_code.map(|code| {
        ProviderDiagnostic::new(error.to_string()).with_classification("account_selection", code)
    });
    let mapped = match error {
        CredentialSelectionError::Cancelled => {
            provider_error(ProviderErrorKind::Cancelled, UpstreamSendState::NotSent)
                .with_retry_prohibited()
        }
        CredentialSelectionError::Timeout => {
            provider_error(ProviderErrorKind::Timeout, UpstreamSendState::NotSent)
                .with_retry_prohibited()
        }
        CredentialSelectionError::ContinuationOwnerChanged => {
            continuation_replay_required_error("scope_unavailable")
        }
        CredentialSelectionError::SessionBound(error) => {
            selection_failure(error).with_retry_prohibited()
        }
        CredentialSelectionError::AdmissionUnavailable(_) => {
            return provider_error(ProviderErrorKind::ProviderInfrastructureUnavailable, UpstreamSendState::NotSent)
                .with_retry_prohibited();
        }
        CredentialSelectionError::QueueRejected(error) => {
            provider_error(error.provider_kind(), UpstreamSendState::NotSent)
        }
        CredentialSelectionError::IneligibleSessionAccountTimeout(_) => provider_error(
            ProviderErrorKind::ConcurrencyQueueTimeout,
            UpstreamSendState::NotSent,
        )
        .with_client_visible_upstream_error(ClientVisibleUpstreamError::new(
            error.to_string(),
            None,
            None,
        )),
        CredentialSelectionError::CapacityUnavailable { retry_after } => {
            let error = provider_error(
                ProviderErrorKind::AccountCapacityUnavailable,
                UpstreamSendState::NotSent,
            );
            match retry_after {
                Some(retry) => error.with_retry_after(*retry),
                None => error,
            }
        }
        CredentialSelectionError::SessionMigrationBlocked => ProviderError::session_migration_blocked(),
        CredentialSelectionError::SessionPolicyRestricted => provider_error(
            ProviderErrorKind::SessionPolicyRestricted,
            UpstreamSendState::NotSent,
        )
        .with_retry_prohibited()
        .with_client_visible_upstream_error(ClientVisibleUpstreamError::new(
            "The gateway found no eligible account for this session after an upstream cyber policy rejection.",
            Some("cyber_policy".to_owned()),
            Some("invalid_request_error".to_owned()),
        )),
        CredentialSelectionError::NoEligibleCredential => provider_error(
            ProviderErrorKind::NoEligibleAccount,
            UpstreamSendState::NotSent,
        ),
        CredentialSelectionError::WebSocketUnavailable { quota_exhausted } => provider_error(
            ProviderErrorKind::NoEligibleAccount,
            UpstreamSendState::NotSent,
        )
        .with_diagnostic(
            ProviderDiagnostic::new(if *quota_exhausted {
                "WebSocket 账号额度耗尽，HTTP/SSE 账号不符合本次传输要求"
            } else {
                "请求需要上游 WebSocket，HTTP/SSE 账号不符合本次传输要求"
            })
            .with_classification("account_selection", "websocket_account_unavailable"),
        )
        .with_client_visible_upstream_error(ClientVisibleUpstreamError::new(
            if *quota_exhausted {
                "WebSocket-compatible accounts have exhausted their quota; HTTP/SSE-only accounts cannot serve this request. Enable WebSocket on an available account or use HTTP/SSE in the client."
            } else {
                "This request requires an upstream WebSocket, but no compatible account is available. Enable WebSocket on an available account or use HTTP/SSE in the client."
            },
            Some("websocket_account_unavailable".to_owned()),
            None,
        )),
        CredentialSelectionError::QuotaExhausted { reset_at } => {
            let error = provider_error(
                ProviderErrorKind::AccountPoolQuotaExhausted,
                UpstreamSendState::NotSent,
            )
            .with_diagnostic(ProviderDiagnostic::new("网关可选账号的额度均已用完"));
            match reset_at {
                Some(at) => error.with_quota_reset_at(*at),
                None => error,
            }
        }
        CredentialSelectionError::AccountSnapshotChanged => provider_error(
            ProviderErrorKind::ProviderInfrastructureUnavailable,
            UpstreamSendState::NotSent,
        )
        .with_diagnostic(
            ProviderDiagnostic::new("OpenAI account changed repeatedly during selection")
                .with_classification("account_selection", "account_snapshot_conflict"),
        ),
        CredentialSelectionError::InvalidCredential(_)
        | CredentialSelectionError::RevisionConflict(_)
        | CredentialSelectionError::Store(_)
        | CredentialSelectionError::Coordinator(_) => provider_error(
            ProviderErrorKind::ProviderInfrastructureUnavailable,
            UpstreamSendState::NotSent,
        ),
        CredentialSelectionError::PolicyRejected | CredentialSelectionError::PolicyFiltered => {
            provider_error(
                ProviderErrorKind::RequestPolicyDenied,
                UpstreamSendState::NotSent,
            )
        }
        CredentialSelectionError::PolicyUnavailable => ProviderError::account_policy_unavailable(),
    };
    match diagnostic {
        Some(diagnostic) => mapped.with_diagnostic(diagnostic),
        None => mapped,
    }
}

pub(super) enum CodexHandshakeAttemptError {
    Client(CodexClientError),
    Cancelled,
    Timeout,
}

pub(super) fn map_handshake_attempt_error(
    error: CodexHandshakeAttemptError,
    account: &ProviderAccount,
) -> MappedProviderFailure {
    match error {
        CodexHandshakeAttemptError::Client(error) => {
            map_client_error(error, UpstreamSendState::Ambiguous, Some(account))
        }
        CodexHandshakeAttemptError::Cancelled => MappedProviderFailure::plain(provider_error(
            ProviderErrorKind::Cancelled,
            UpstreamSendState::Ambiguous,
        )),
        CodexHandshakeAttemptError::Timeout => MappedProviderFailure::plain(provider_error(
            ProviderErrorKind::Timeout,
            UpstreamSendState::Ambiguous,
        )),
    }
}

pub(super) fn map_stream_error(error: CodexClientError) -> MappedProviderFailure {
    let allows_pre_delivery_retry = stream_transport_allows_pre_delivery_retry(&error);
    let websocket_failure = error.transport() == Some(CodexBackendTransport::WebSocket);
    let mut failure = map_client_error(error, UpstreamSendState::Sent, None);
    failure.websocket_transport_retryable = allows_pre_delivery_retry && websocket_failure;
    if allows_pre_delivery_retry && !websocket_failure {
        failure.error = failure.error.with_pre_delivery_retry();
    }
    failure
}

pub(super) fn stream_transport_allows_pre_delivery_retry(error: &CodexClientError) -> bool {
    match error {
        CodexClientError::Http(_)
        | CodexClientError::HttpJson(_)
        | CodexClientError::ErrorBodyRead { .. }
        | CodexClientError::StreamIdleTimeout { .. } => true,
        CodexClientError::WebSocket(error) => !matches!(
            error.classified(),
            CodexWebSocketExchangeError::InvalidRequest(_)
                | CodexWebSocketExchangeError::Upstream(_)
                | CodexWebSocketExchangeError::ContinuationUnavailable { .. }
        ),
        _ => false,
    }
}

pub(super) fn map_canonical_error(
    error: CodexCanonicalError,
    diagnostics: &CodexUpstreamDiagnostics,
    rate_limit_headers: &[(String, String)],
    replay_boundary: ReplayBoundary,
    full_input_retry: Option<NonZeroU32>,
) -> MappedProviderFailure {
    match error {
        CodexCanonicalError::Protocol(error) => MappedProviderFailure::plain(error),
        CodexCanonicalError::Upstream(failure) => map_upstream_failure(
            CodexUpstreamFailure::from_sse_failure(
                &failure,
                diagnostics,
                // 响应头在开始消费流时已写回，流内失败不重放同一批 Cookie
                &[],
                rate_limit_headers,
                CodexUpstreamSendPhase::AfterPayload,
            ),
            None,
            replay_boundary,
            full_input_retry,
        ),
    }
}

pub(super) fn map_client_error(
    error: CodexClientError,
    uncertain_state: UpstreamSendState,
    handshake_account: Option<&ProviderAccount>,
) -> MappedProviderFailure {
    if let CodexClientError::Outbound(error) = error {
        return MappedProviderFailure::plain(*error);
    }
    let local_connection_capacity = crate::transport::connection::is_admission_failure(&error);
    let diagnostic = if local_connection_capacity {
        Some(
            ProviderDiagnostic::new("OpenAI local connection capacity unavailable")
                .with_classification("admission", "local_connection_capacity"),
        )
    } else {
        client_diagnostic(
            &error,
            handshake_account.is_some_and(|account| account.outbound_proxy().is_some()),
        )
    };
    let raw_upstream_error = match &error {
        CodexClientError::WebSocket(error) => websocket_raw_error(error),
        _ => None,
    };
    let continuation_failure = match &error {
        CodexClientError::WebSocket(error)
            if error.continuation_unavailable_reason()
                == Some(PreviousResponseUnavailableReason::ConnectionBusy) =>
        {
            Some(ContinuationFailure::Busy)
        }
        CodexClientError::WebSocket(error) if error.continuation_unavailable_reason().is_some() => {
            Some(ContinuationFailure::HistoryUnavailable)
        }
        _ => None,
    };
    let continuation_unavailable_reason = match &error {
        CodexClientError::WebSocket(error) => error
            .continuation_unavailable_reason()
            .map(PreviousResponseUnavailableReason::as_str),
        _ => None,
    };
    let connection_observation = match &error {
        CodexClientError::WebSocket(error) => error.connection_observation().map(|observation| {
            ProviderConnectionObservation::new(
                observation.connection_id().to_string(),
                observation.exit_reason().to_owned(),
                observation.age_ms(),
                observation.idle_ms(),
            )
        }),
        _ => None,
    };
    let observation = handshake_account.and_then(|_| codex_error_observation(&error));
    if let Some(failure) = error.upstream_failure() {
        return map_upstream_failure(
            failure,
            observation,
            ReplayBoundary::BeforeSemanticOutput,
            None,
        );
    }
    let connect_retry = !local_connection_capacity
        && matches!(&error, CodexClientError::Http(error) if transient_http_connect(error));
    let mut failure = match &error {
        CodexClientError::Outbound(_) | CodexClientError::Privacy(_) => {
            MappedProviderFailure::plain(
                provider_error(
                    ProviderErrorKind::InvalidRequest,
                    UpstreamSendState::NotSent,
                )
                .with_retry_prohibited()
                .with_client_visible_upstream_error(
                    ClientVisibleUpstreamError::new(
                        "A gateway privacy rule could not process this request.",
                        Some("privacy_policy_rejected".to_owned()),
                        Some("invalid_request_error".to_owned()),
                    ),
                ),
            )
        }
        CodexClientError::ConnectionBudgetExhausted => MappedProviderFailure::plain(
            provider_error(ProviderErrorKind::Timeout, UpstreamSendState::NotSent)
                .with_connection_retry(gateway_core::engine::AttemptTransport::Fallback),
        ),
        CodexClientError::Upstream { .. } => MappedProviderFailure::plain(provider_error(
            ProviderErrorKind::Protocol,
            UpstreamSendState::Sent,
        )),
        CodexClientError::InvalidHeaderName(_)
        | CodexClientError::InvalidHeaderValue(_)
        | CodexClientError::WebSocketEncode(_)
        | CodexClientError::RequestBodyEncode(_)
        | CodexClientError::RequestCompression(_)
        | CodexClientError::ModelCatalog(_)
        | CodexClientError::CustomCa(_) => MappedProviderFailure::plain(provider_error(
            ProviderErrorKind::Protocol,
            UpstreamSendState::NotSent,
        )),
        CodexClientError::StreamSetupTimeout { headers, .. } => {
            // 上传可能已经完成，残缺的错误正文也不能证明本次请求可安全重放
            let mut error = provider_error(ProviderErrorKind::Timeout, uncertain_state);
            if let Some(headers) = headers {
                if let Some(status) = headers.diagnostics.status_code {
                    error = error.with_status(status);
                }
                if let Some(id) = &headers.diagnostics.request_id {
                    error = error.with_upstream_request_id(OpaqueUpstreamValue::new(id.clone()));
                }
            }
            MappedProviderFailure::plain(error)
        }
        CodexClientError::StreamIdleTimeout { .. } => MappedProviderFailure::plain(provider_error(
            ProviderErrorKind::Timeout,
            UpstreamSendState::Sent,
        )),
        CodexClientError::InvalidSse(_) => MappedProviderFailure::plain(provider_error(
            ProviderErrorKind::Protocol,
            UpstreamSendState::Sent,
        )),
        CodexClientError::ErrorBodyRead {
            source,
            status,
            diagnostics,
            ..
        } => {
            // 已知响应头只补充观测事实；不将残缺响应重新分类成可换号重放的上游拒绝
            let mut error = provider_error(
                if source.is_timeout() {
                    ProviderErrorKind::Timeout
                } else {
                    ProviderErrorKind::Transport
                },
                uncertain_state,
            )
            .with_status(status.as_u16());
            if let Some(request_id) = &diagnostics.request_id {
                error =
                    error.with_upstream_request_id(OpaqueUpstreamValue::new(request_id.clone()));
            }
            MappedProviderFailure::plain(error)
        }
        CodexClientError::Http(error) | CodexClientError::HttpJson(error) => {
            let send_state = if error.is_connect() {
                UpstreamSendState::NotSent
            } else {
                uncertain_state
            };
            MappedProviderFailure::plain(provider_error(
                if error.is_timeout() {
                    ProviderErrorKind::Timeout
                } else {
                    ProviderErrorKind::Transport
                },
                send_state,
            ))
        }
        CodexClientError::WebSocket(error) if error.continuation_unavailable_reason().is_some() => {
            let mut failure = MappedProviderFailure::plain(continuation_replay_error(
                continuation_unavailable_reason.unwrap_or("scope_unavailable"),
                websocket_send_state(error),
            ));
            if !error.message_too_big_close()
                && let Some(client_visible_error) = websocket_client_visible_error(error)
            {
                failure.error = failure
                    .error
                    .with_client_visible_upstream_error(client_visible_error);
            }
            failure
        }
        CodexClientError::WebSocket(error) => {
            let client_visible_error = websocket_client_visible_error(error);
            let mut failure = MappedProviderFailure::plain(provider_error(
                websocket_error_kind(error),
                websocket_send_state(error),
            ));
            if matches!(
                error.classified(),
                CodexWebSocketExchangeError::MessageTooLarge
            ) || error.message_too_big_close()
            {
                // 首条文本前可回退的 1009 已在 transport 处理；预热或已收到回复时禁止重放
                failure.error = failure.error.with_retry_prohibited();
            }
            if let CodexWebSocketExchangeError::ConnectionLimitReached(upstream) =
                error.classified()
            {
                failure.error = failure.error.with_replay_safe();
                failure.websocket_cooldown_hint =
                    upstream.retry_after_seconds.map(Duration::from_secs);
                if let Some(code) = upstream.upstream_code.as_ref() {
                    failure.error = failure
                        .error
                        .with_upstream_code(OpaqueUpstreamValue::new(code.clone()));
                }
                if let Some(status) = upstream.explicit_status_code {
                    failure.error = failure.error.with_status(status);
                }
                if let Some(request_id) = &upstream.request_id {
                    failure.error = failure
                        .error
                        .with_upstream_request_id(OpaqueUpstreamValue::new(request_id.clone()));
                }
            }
            if let Some(client_visible_error) = client_visible_error {
                failure.error = failure
                    .error
                    .with_client_visible_upstream_error(client_visible_error);
            }
            failure
        }
    };
    if local_connection_capacity {
        failure.error = provider_error(
            ProviderErrorKind::ProviderInfrastructureUnavailable,
            UpstreamSendState::NotSent,
        );
    }
    if connect_retry {
        failure.error = failure
            .error
            .with_connection_retry(gateway_core::engine::AttemptTransport::Fallback);
    }
    if let Some(continuation_failure) = continuation_failure {
        failure.error = failure
            .error
            .with_continuation_failure(continuation_failure)
            .with_continuation_recovery_disposition(
                ContinuationRecoveryDisposition::ClientReplayRequired,
            );
    }
    if let Some(diagnostic) = diagnostic {
        if diagnostic.proxy_hint() == Some(ProxyConnectionHint::Unreachable)
            && let Some(proxy) = handshake_account.and_then(ProviderAccount::outbound_proxy)
        {
            failure.error = failure.error.with_unreachable_proxy(proxy.dial_endpoint());
        }
        failure.error = failure.error.with_diagnostic(diagnostic);
    }
    if let Some(raw) = raw_upstream_error {
        failure.error = failure.error.with_raw_upstream_error(raw);
    }
    if let Some(connection_observation) = connection_observation {
        failure.error = failure
            .error
            .with_connection_observation(connection_observation);
    }
    // Reqwest 的请求 URL 可能携带认证参数；原因链保留，请求方向的 URL 不进入运维详情
    let mut request_url_redacted = false;
    let error = match error {
        CodexClientError::Http(source) => {
            request_url_redacted = source.url().is_some();
            CodexClientError::Http(source.without_url())
        }
        CodexClientError::HttpJson(source) => {
            request_url_redacted = source.url().is_some();
            CodexClientError::HttpJson(source.without_url())
        }
        CodexClientError::ErrorBodyRead {
            source,
            status,
            diagnostics,
            transport,
            transport_metrics,
        } => {
            request_url_redacted = source.url().is_some();
            CodexClientError::ErrorBodyRead {
                source: source.without_url(),
                status,
                diagnostics,
                transport,
                transport_metrics,
            }
        }
        error => error,
    };
    failure.error = failure.error.with_source(error);
    if request_url_redacted {
        failure.error = failure.error.redact_sensitive_context("request URL");
    }
    failure.observation = observation;
    failure
}

/// 在消费 transport 错误前提取可持久化事实，不能使用可能携带 URL/凭据的 Display
pub(super) fn client_diagnostic(
    error: &CodexClientError,
    uses_account_proxy: bool,
) -> Option<ProviderDiagnostic> {
    let (stage, code, message) = match error {
        CodexClientError::ConnectionBudgetExhausted => (
            "connect",
            "connection_budget_exhausted",
            "OpenAI connection recovery budget exhausted".to_owned(),
        ),
        CodexClientError::WebSocket(error) => return Some(websocket_diagnostic(error)),
        CodexClientError::StreamSetupTimeout {
            timeout, headers, ..
        } => match headers {
            None => (
                "exchange",
                "http_timeout",
                format!(
                    "OpenAI HTTP stream setup timed out after {timeout:?} before receiving response headers"
                ),
            ),
            Some(_) => (
                "receive",
                "http_timeout",
                format!(
                    "OpenAI HTTP stream setup timed out after {timeout:?} while reading the error body"
                ),
            ),
        },
        CodexClientError::ErrorBodyRead { status, source, .. } => {
            return Some(
                ProviderDiagnostic::new(format!(
                    "OpenAI HTTP error response body read failed: status={status}; complete body unavailable"
                ))
                .with_io_cause(source)
                .with_classification("receive", "body_read_failed"),
            );
        }
        CodexClientError::Http(error) | CodexClientError::HttpJson(error) => {
            let (stage, code) = if error.is_builder() {
                ("prepare", "http_request_build_failed")
            } else if error.is_connect() && error.is_timeout() {
                ("connect", "http_connect_timeout")
            } else if error.is_connect() {
                ("connect", "http_connect_failed")
            } else if error.is_timeout() {
                ("exchange", "http_timeout")
            } else if error.is_decode() {
                ("decode", "http_decode_failed")
            } else if error.is_body() {
                ("receive", "http_body_failed")
            } else {
                ("exchange", "http_transport_failed")
            };
            let diagnostic = ProviderDiagnostic::new(format!(
                "OpenAI HTTP failure: stage={stage}, cause={code}"
            ))
            .with_classification(stage, code)
            .with_io_cause(error);
            return Some(if uses_account_proxy && error.is_connect() {
                diagnostic.with_proxy_hint(if http_proxy_dial_failed(error) {
                    ProxyConnectionHint::Unreachable
                } else {
                    ProxyConnectionHint::CheckProxy
                })
            } else {
                diagnostic
            });
        }
        CodexClientError::StreamIdleTimeout { timeout } => (
            "receive",
            "receive_idle_timeout",
            format!("OpenAI HTTP response event idle timeout after {timeout:?}"),
        ),
        CodexClientError::InvalidSse(_) => (
            "decode",
            "invalid_sse",
            "OpenAI HTTP returned an invalid Responses event stream".to_owned(),
        ),
        CodexClientError::Outbound(_) => return None,
        CodexClientError::Privacy(error) => (
            "prepare",
            "privacy_policy_rejected",
            format!("Privacy rule {}: {}", error.rule_index + 1, error.reason),
        ),
        CodexClientError::InvalidHeaderName(_) => (
            "prepare",
            "invalid_header_name",
            "OpenAI request header name is invalid".to_owned(),
        ),
        CodexClientError::InvalidHeaderValue(_) => (
            "prepare",
            "invalid_header_value",
            "OpenAI request header value is invalid".to_owned(),
        ),
        CodexClientError::WebSocketEncode(_) | CodexClientError::RequestBodyEncode(_) => (
            "prepare",
            "request_encode_failed",
            "OpenAI request encoding failed".to_owned(),
        ),
        CodexClientError::RequestCompression(_) => (
            "prepare",
            "request_compression_failed",
            "OpenAI request compression failed".to_owned(),
        ),
        CodexClientError::CustomCa(error) => return Some(custom_ca_diagnostic(error)),
        CodexClientError::ModelCatalog(_) => (
            "prepare",
            "model_catalog_invalid",
            "OpenAI model catalog validation failed".to_owned(),
        ),
        CodexClientError::Upstream { .. } => return None,
    };
    Some(ProviderDiagnostic::new(message).with_classification(stage, code))
}

pub(super) fn profile_diagnostic(
    error: &crate::profile::selection::ClientProfileError,
) -> ProviderDiagnostic {
    use crate::profile::selection::ClientProfileError;
    let code = match error {
        ClientProfileError::Invalid => "request_profile_invalid",
        ClientProfileError::InvalidInstallationSeed => "request_profile_installation_seed_invalid",
        ClientProfileError::InvalidUserAgent => "request_profile_user_agent_invalid",
        ClientProfileError::CompanionHeadersRequired => "request_profile_headers_required",
        ClientProfileError::CompanionHeadersConflict => "request_profile_headers_conflict",
        ClientProfileError::ReleaseUnavailable => "request_profile_release_unavailable",
    };
    // 此类型的 Display 全部由本地固定文案组成，不包含配置字段
    ProviderDiagnostic::new(error.to_string()).with_classification("prepare", code)
}

fn custom_ca_diagnostic(error: &crate::transport::tls::CustomCaError) -> ProviderDiagnostic {
    use crate::transport::tls::CustomCaError;
    let (code, message) = match error {
        CustomCaError::ProxyConfiguration => {
            return ProviderDiagnostic::new("OpenAI account proxy configuration is invalid")
                .with_classification("prepare", "account_proxy_invalid")
                .with_proxy_hint(ProxyConnectionHint::InvalidConfiguration);
        }
        CustomCaError::ReadCaFile { source_env, .. } => (
            "custom_ca_read_failed",
            format!("OpenAI CA certificate file selected by {source_env} could not be read"),
        ),
        CustomCaError::InvalidCaFile { source_env, .. } => (
            "custom_ca_invalid",
            format!("OpenAI CA certificate file selected by {source_env} is not valid PEM"),
        ),
        CustomCaError::RegisterCertificate {
            certificate_index, ..
        }
        | CustomCaError::RegisterRustlsCertificate {
            certificate_index, ..
        } => (
            "custom_ca_registration_failed",
            format!("OpenAI CA certificate #{certificate_index} could not be registered"),
        ),
        CustomCaError::BuildClientWithCustomCa { .. } => (
            "custom_ca_client_build_failed",
            "OpenAI HTTP client with custom CA certificates could not be built".to_owned(),
        ),
        CustomCaError::BuildClientWithSystemRoots(_) => (
            "system_tls_client_build_failed",
            "OpenAI HTTP client with system root certificates could not be built".to_owned(),
        ),
        CustomCaError::LoadNativeRoots(_) => (
            "system_tls_roots_unavailable",
            "OpenAI system root certificates could not be loaded".to_owned(),
        ),
    };
    ProviderDiagnostic::new(message)
        .with_classification("prepare", code)
        .with_io_cause(error)
}

fn websocket_diagnostic(error: &CodexWebSocketExchangeError) -> ProviderDiagnostic {
    let (stage, code) = match error.diagnostic_cause() {
        CodexWebSocketExchangeError::Connect { .. } => (
            "connect",
            error
                .transport_failure_reason()
                .unwrap_or("websocket_connect_failed"),
        ),
        CodexWebSocketExchangeError::ConnectTimeout { .. } => ("connect", "connect_timeout"),
        CodexWebSocketExchangeError::SharedConnectFailed => ("connect", "shared_connect_failed"),
        CodexWebSocketExchangeError::OriginCircuitOpen => ("connect", "origin_circuit_open"),
        CodexWebSocketExchangeError::OriginHalfOpenBusy => ("connect", "origin_half_open_busy"),
        CodexWebSocketExchangeError::Outbound(_) => ("prepare", "outbound_denied"),
        CodexWebSocketExchangeError::InvalidRequest(_) => ("prepare", "invalid_request"),
        CodexWebSocketExchangeError::SendTimeout { .. } => ("send", "send_timeout"),
        CodexWebSocketExchangeError::SendNotStarted => ("send", "send_not_started"),
        CodexWebSocketExchangeError::MessageTooLarge => ("prepare", "websocket_message_too_large"),
        CodexWebSocketExchangeError::ReceiveIdleTimeout { .. } => {
            ("receive", "receive_idle_timeout")
        }
        CodexWebSocketExchangeError::InvalidSse(_) => ("decode", "invalid_sse"),
        CodexWebSocketExchangeError::UnexpectedBinaryEvent => ("decode", "unexpected_binary_event"),
        CodexWebSocketExchangeError::ClosedBeforeTerminal(_) => ("receive", "upstream_close"),
        CodexWebSocketExchangeError::StreamEndedBeforeTerminal { reason, .. } => {
            ("receive", *reason)
        }
        CodexWebSocketExchangeError::ConnectionLimitReached(_) => {
            ("upstream", "connection_limit_reached")
        }
        CodexWebSocketExchangeError::ContinuationUnavailable { .. } => {
            ("prepare", "continuation_unavailable")
        }
        CodexWebSocketExchangeError::Upstream(_) => ("connect", "websocket_opening_rejected"),
        _ => (
            "exchange",
            error
                .transport_failure_reason()
                .unwrap_or("websocket_transport_failed"),
        ),
    };
    let diagnostic = websocket_diagnostic_message(error).with_classification(stage, code);
    match error.classified() {
        CodexWebSocketExchangeError::Connect {
            proxy_hint: Some(hint),
            ..
        }
        | CodexWebSocketExchangeError::ConnectTimeout {
            proxy_hint: Some(hint),
            ..
        } => diagnostic.with_proxy_hint(*hint),
        _ => diagnostic,
    }
}

fn websocket_diagnostic_message(error: &CodexWebSocketExchangeError) -> ProviderDiagnostic {
    if let Some(close) = error.close_before_terminal() {
        let mut message = close.code().map_or_else(
            || "OpenAI WebSocket closed before a terminal response".to_owned(),
            |code| {
                format!("OpenAI WebSocket closed before a terminal response (close code {code})")
            },
        );
        if let Some(last_event_type) = close.last_event_type() {
            message.push_str("; last event type: ");
            message.push_str(last_event_type);
        }
        return ProviderDiagnostic::new(message);
    }

    if let Some(reason) = error.transport_failure_reason() {
        if matches!(
            error.diagnostic_cause(),
            CodexWebSocketExchangeError::Connect { .. }
        ) {
            return ProviderDiagnostic::new(format!(
                "OpenAI WebSocket connection failed before payload send ({reason})"
            ));
        }
        return ProviderDiagnostic::new(if reason == "reset_without_closing_handshake" {
            "OpenAI WebSocket disconnected without a closing handshake after payload send; result is ambiguous".to_owned()
        } else {
            format!(
                "OpenAI WebSocket transport failed after payload send ({reason}); result is ambiguous"
            )
        });
    }

    ProviderDiagnostic::new(match error.diagnostic_cause() {
        CodexWebSocketExchangeError::Outbound(_) => {
            "OpenAI account outbound request denied".to_owned()
        }
        CodexWebSocketExchangeError::InvalidRequest(_) => {
            "OpenAI WebSocket request could not be constructed".to_owned()
        }
        CodexWebSocketExchangeError::Transport(_)
        | CodexWebSocketExchangeError::PostSendAmbiguous { .. } => {
            "OpenAI WebSocket transport failed after payload send; result is ambiguous".to_owned()
        }
        CodexWebSocketExchangeError::Connect { .. } => {
            "OpenAI WebSocket connection failed before payload send".to_owned()
        }
        CodexWebSocketExchangeError::ConnectTimeout { timeout, .. } => {
            format!("OpenAI WebSocket connection timed out after {timeout:?}")
        }
        CodexWebSocketExchangeError::OriginCircuitOpen => {
            "OpenAI WebSocket origin circuit is open".to_owned()
        }
        CodexWebSocketExchangeError::OriginHalfOpenBusy => {
            "OpenAI WebSocket origin half-open probe is busy".to_owned()
        }
        CodexWebSocketExchangeError::SharedConnectFailed => {
            "OpenAI shared WebSocket connection failed before payload send".to_owned()
        }
        CodexWebSocketExchangeError::SendNotStarted => {
            "OpenAI WebSocket connection closed before payload send started".to_owned()
        }
        CodexWebSocketExchangeError::MessageTooLarge => {
            "OpenAI WebSocket request exceeds the advertised message size limit before send"
                .to_owned()
        }
        CodexWebSocketExchangeError::SendTimeout { timeout } => {
            format!("OpenAI WebSocket payload send timed out after {timeout:?}")
        }
        CodexWebSocketExchangeError::InvalidSse(_) => {
            "OpenAI WebSocket returned an invalid Responses event stream".to_owned()
        }
        CodexWebSocketExchangeError::Upstream(upstream) => format!(
            "OpenAI WebSocket opening was rejected with status {}",
            upstream.status_code
        ),
        CodexWebSocketExchangeError::ConnectionLimitReached(_) => {
            "OpenAI requested a new WebSocket connection".to_owned()
        }
        CodexWebSocketExchangeError::ContinuationUnavailable { reason, .. } => {
            format!("OpenAI connection-local previous response is unavailable: {reason}")
        }
        CodexWebSocketExchangeError::ReceiveIdleTimeout { timeout } => {
            format!("OpenAI WebSocket receive idle timeout after {timeout:?}")
        }
        CodexWebSocketExchangeError::UnexpectedBinaryEvent => {
            "OpenAI WebSocket returned an unexpected binary event".to_owned()
        }
        CodexWebSocketExchangeError::StreamEndedBeforeTerminal {
            reason,
            timeout,
            last_event_type,
        } => {
            let mut message =
                format!("OpenAI WebSocket stream ended before a terminal response ({reason})");
            if let Some(timeout) = timeout {
                message.push_str(&format!("; local Pong write timeout after {timeout:?}"));
            }
            if let Some(last_event_type) = last_event_type {
                message.push_str("; last event type: ");
                message.push_str(last_event_type);
            }
            message
        }
        CodexWebSocketExchangeError::ReusedConnectionDiedBeforeFirstEvent { .. } => {
            "Reused OpenAI WebSocket died before the first upstream event".to_owned()
        }
        CodexWebSocketExchangeError::ClosedBeforeTerminal(_) => {
            unreachable!("close-before-terminal errors are handled before the variant match")
        }
        CodexWebSocketExchangeError::ConnectionObserved { .. } => {
            unreachable!("classified websocket errors never retain observation wrappers")
        }
    })
}

fn websocket_raw_error(error: &CodexWebSocketExchangeError) -> Option<RawUpstreamError> {
    if let CodexWebSocketExchangeError::ConnectionLimitReached(failure) = error.classified() {
        return Some(RawUpstreamError::new(failure.raw_body().to_owned()));
    }
    let close = error.close_before_terminal()?;
    Some(RawUpstreamError::new(
        json!({
            "type": "websocket.close",
            "code": close.code(),
            "reason": close.reason(),
            "last_event_type": close.last_event_type(),
        })
        .to_string(),
    ))
}

pub(super) fn websocket_client_visible_error(
    error: &CodexWebSocketExchangeError,
) -> Option<ClientVisibleUpstreamError> {
    if matches!(
        error.classified(),
        CodexWebSocketExchangeError::MessageTooLarge
    ) {
        return Some(ClientVisibleUpstreamError::new(
            "The WebSocket request exceeds the server's message size limit.".to_owned(),
            Some("websocket_message_too_large".to_owned()),
            Some("invalid_request_error".to_owned()),
        ));
    }
    if let CodexWebSocketExchangeError::ConnectionLimitReached(failure) = error.classified() {
        return Some(ClientVisibleUpstreamError::new(
            failure.message.clone(),
            failure.upstream_code.clone(),
            failure.upstream_type.clone(),
        ));
    }
    let close = error.close_before_terminal()?;
    let message_too_big = close.code() == Some(WEBSOCKET_CLOSE_MESSAGE_TOO_BIG);
    let message = close
        .reason()
        .filter(|reason| !reason.is_empty())
        .map_or_else(
            || {
                if message_too_big {
                    "The upstream WebSocket message is too large.".to_owned()
                } else if let Some(code) = close.code() {
                    format!(
                        "The upstream WebSocket closed before the response completed (code {code})."
                    )
                } else {
                    "The upstream WebSocket closed before the response completed.".to_owned()
                }
            },
            str::to_owned,
        );
    // RFC 6455 close 1009 是请求过大，客户端需收到可行动的错误码
    let (code, error_type) = if message_too_big {
        (Some("message_too_big".to_owned()), "invalid_request_error")
    } else {
        (
            close.code().map(|code| code.to_string()),
            "websocket_close_error",
        )
    };
    Some(ClientVisibleUpstreamError::new(
        message,
        code,
        Some(error_type.to_owned()),
    ))
}

/// OpenAI 按拒绝场景选择退避、超限和耗尽策略，等待与次数由 Core 统一裁决
fn apply_transient_retry_policy(
    error: ProviderError,
    failure: &CodexUpstreamFailure,
) -> ProviderError {
    if !error.replay_is_safe() {
        return error;
    }
    if error.kind() == ProviderErrorKind::UpstreamCapacityUnavailable {
        error.with_transient_retry_and_limit_policy(
            Duration::from_millis(500),
            Duration::from_secs(8),
            Duration::ZERO,
            TransientRetryPolicy::RetryThenRotateAccount,
            RetryAfterLimitPolicy::UseOverloadAction,
        )
    } else if failure.is_retryable_server_error() {
        // 普通 503 只在原账号内恢复，超限直接返回错误
        error.with_transient_retry(
            Duration::from_millis(500),
            Duration::from_secs(2),
            crate::jitter::server_error_retry_jitter(crate::jitter::random_u64()),
            TransientRetryPolicy::RetryThenReturnError,
        )
    } else {
        error
    }
}

fn map_upstream_failure(
    mut failure: CodexUpstreamFailure,
    observation: Option<ProviderResponseObservation>,
    replay_boundary: ReplayBoundary,
    full_input_retry: Option<NonZeroU32>,
) -> MappedProviderFailure {
    let category = failure.category();
    let cyber_policy_failure = failure
        .status
        .is_some_and(|status| status.is_client_error())
        && is_cyber_policy_code(failure.code.as_deref());
    let continuation_summary = failure.upstream_code().and_then(history_failure_summary);
    let send_state = upstream_send_state(failure.send_phase);
    let (error_kind, summary) = if let Some(summary) = continuation_summary {
        (ProviderErrorKind::ContinuationRecoveryRequired, summary)
    } else {
        upstream_failure_summary(category, failure.upstream_code())
    };
    let mut error = provider_error(error_kind, send_state)
        .with_upstream_failure_fields(failure.upstream_fields.clone());
    if category == CodexFailureCategory::ModelUnsupported {
        error = error.with_account_model_unsupported();
    }
    let replay_safe = failure.replay_is_safe() || cyber_policy_failure;
    // WS opening 的 426 是明确的传输切换信号；普通拒绝不能仅凭 NotSent 触发换号
    let upgrade_required = failure.send_phase == CodexUpstreamSendPhase::BeforePayload
        && failure.status == Some(reqwest::StatusCode::UPGRADE_REQUIRED);
    if let Some(index) = full_input_retry
        && replay_boundary.permits_provider_proof()
        && failure.status == Some(reqwest::StatusCode::BAD_REQUEST)
        && error_kind == ProviderErrorKind::InvalidRequest
        && !failure.no_more_retry
    {
        // https://github.com/zyycn/codex-proxy-rs/issues/1006
        // 只请求同账号传输恢复，不授予普通换号重放资格
        error = error
            .with_continuation_failure(ContinuationFailure::HistoryUnavailable)
            .with_pre_delivery_transport_retry(
                index,
                Duration::from_secs(failure.retry_after_seconds.unwrap_or(0)),
            );
    } else if category == CodexFailureCategory::FlexUnavailable
        || (!replay_safe && continuation_summary.is_none() && !upgrade_required)
    {
        error = error.with_retry_prohibited();
    }
    error = error.with_raw_upstream_error(RawUpstreamError::new(failure.raw_body.clone()));
    if let Some(message) = failure.client_message.as_ref() {
        error = error.with_client_visible_upstream_error(ClientVisibleUpstreamError::new(
            message.clone(),
            failure.client_code.clone(),
            failure.client_error_type.clone(),
        ));
    }
    if let Some(response) = failure.client_response.take() {
        let response = (*response).into_parts();
        error = error.with_client_visible_upstream_response(
            ClientVisibleUpstreamResponse::new(
                response.status,
                response.content_type,
                response.body,
            )
            .with_headers(
                response
                    .client_headers
                    .into_iter()
                    .map(|(name, value)| ProviderResponseHeader::new(name, value))
                    .collect(),
            ),
        );
    }
    if let Some(status) = failure.status {
        error = error.with_status(status.as_u16());
    }
    if replay_boundary.permits_provider_proof() && replay_safe {
        error = error.with_replay_safe();
    }
    if continuation_summary.is_some() {
        error = error
            .with_continuation_failure(ContinuationFailure::HistoryUnavailable)
            .with_continuation_recovery_disposition(
                ContinuationRecoveryDisposition::ClientReplayRequired,
            )
            .with_continuation_unavailable_reason("upstream_rejected");
    }
    if let Some(retry_after) = failure.retry_after_seconds.map(Duration::from_secs) {
        error = error.with_retry_after(retry_after);
    }
    error = apply_transient_retry_policy(error, &failure);
    if failure.no_more_retry {
        // 保留耗尽策略供 Core 决定换号或返回错误，但不再对当前账号退避
        error = error.with_same_account_retry_blocked();
    }
    if let Some(code) = failure.upstream_code() {
        error = error.with_upstream_code(OpaqueUpstreamValue::new(code.to_owned()));
    }
    if let Some(request_id) = failure.request_id.as_deref() {
        error = error.with_upstream_request_id(OpaqueUpstreamValue::new(request_id.to_owned()));
    }
    let summary = if cyber_policy_failure {
        "请求被上游安全策略拦截"
    } else {
        summary
    };
    error = error.with_diagnostic(
        ProviderDiagnostic::new(summary).with_classification("upstream", "upstream_rejected"),
    );
    MappedProviderFailure {
        error,
        websocket_transport_retryable: false,
        websocket_cooldown_hint: None,
        account_failure: account_failure(&failure),
        error_message: failure.client_message,
        cyber_policy_failure,
        model_cooldown: match category {
            CodexFailureCategory::ModelUnsupported => Some(ModelCooldown::Unsupported),
            CodexFailureCategory::TurnRateLimited => {
                // 流内错误的 Retry-After 从错误发生时计时，不能使用早先的连接响应头时间
                let now = std::time::SystemTime::now();
                let duration = failure
                    .retry_after_seconds
                    .map(Duration::from_secs)
                    .unwrap_or(crate::credential::DEFAULT_RATE_LIMIT_COOLDOWN);
                Some(ModelCooldown::RateLimited(
                    now.checked_add(duration).unwrap_or(now),
                ))
            }
            _ => None,
        },
        // 普通 5xx 与未知流内错误不足以证明容量拒绝，不能用于冻结账号
        set_cookie_headers: failure.set_cookie_headers,
        response_origin: failure.response_origin,
        rate_limit_headers: failure.rate_limit_headers,
        headers_observed_at: failure.headers_observed_at,
        observation,
        capture_response_cookies: !matches!(
            category,
            CodexFailureCategory::CloudflareChallenge | CodexFailureCategory::CloudflarePathBlocked
        ),
    }
}

pub(super) fn is_cyber_policy_code(code: Option<&str>) -> bool {
    code.is_some_and(|code| code.trim().eq_ignore_ascii_case("cyber_policy"))
}

fn history_failure_summary(code: &str) -> Option<&'static str> {
    let code = code.trim();
    if code.eq_ignore_ascii_case("previous_response_not_found") {
        Some("上游找不到先前的响应")
    } else if code.eq_ignore_ascii_case("invalid_encrypted_content") {
        Some("上游拒绝了加密的历史内容")
    } else if code.eq_ignore_ascii_case("missing_tool_output")
        || code.eq_ignore_ascii_case("no_tool_output")
    {
        Some("对话历史缺少工具调用结果")
    } else {
        None
    }
}

fn upstream_failure_summary(
    category: CodexFailureCategory,
    code: Option<&str>,
) -> (ProviderErrorKind, &'static str) {
    match category {
        CodexFailureCategory::ModelUnsupported => {
            (ProviderErrorKind::Unsupported, "上游账号不支持此模型")
        }
        CodexFailureCategory::CredentialExpired => {
            (ProviderErrorKind::Unauthorized, "上游账号凭据无效")
        }
        CodexFailureCategory::IdentityVerificationRequired => {
            (ProviderErrorKind::PermissionDenied, "上游账号需要验证身份")
        }
        CodexFailureCategory::Banned => (ProviderErrorKind::PermissionDenied, "上游账号已被停用"),
        CodexFailureCategory::UsageLimitExhausted => (
            ProviderErrorKind::QuotaExhausted,
            "当前用量窗口的额度已用完",
        ),
        CodexFailureCategory::QuotaExhausted => {
            (ProviderErrorKind::QuotaExhausted, "上游账号额度已用完")
        }
        CodexFailureCategory::SpendLimitExceeded => {
            (ProviderErrorKind::QuotaExhausted, "已达到上游 API 支出上限")
        }
        CodexFailureCategory::RateLimited => (ProviderErrorKind::RateLimited, "上游请求频率受限"),
        CodexFailureCategory::TurnRateLimited => {
            (ProviderErrorKind::RateLimited, "当前账号的模型请求频率受限")
        }
        CodexFailureCategory::ToolRateLimited => {
            (ProviderErrorKind::RateLimited, "上游工具请求频率受限")
        }
        CodexFailureCategory::CloudflareChallenge => {
            (ProviderErrorKind::Unavailable, "Cloudflare 要求验证请求")
        }
        CodexFailureCategory::CloudflarePathBlocked => {
            (ProviderErrorKind::Unavailable, "上游接口返回空的 404 响应")
        }
        CodexFailureCategory::FlexUnavailable => {
            (ProviderErrorKind::Unavailable, "Flex 服务容量不足")
        }
        CodexFailureCategory::CapacityUnavailable => (
            ProviderErrorKind::UpstreamCapacityUnavailable,
            "上游模型容量不足",
        ),
        CodexFailureCategory::InvalidRequest => {
            let summary = match code.map(str::trim) {
                Some(code) if code.eq_ignore_ascii_case("unsupported_value") => {
                    "上游不支持该参数值"
                }
                Some(code) if code.eq_ignore_ascii_case("invalid_prompt") => "上游拒绝了提示词",
                Some(code) if code.eq_ignore_ascii_case("context_length_exceeded") => {
                    "输入超出模型上下文长度"
                }
                _ => "上游拒绝了请求参数",
            };
            (ProviderErrorKind::InvalidRequest, summary)
        }
        CodexFailureCategory::PermissionDenied => (
            ProviderErrorKind::PermissionDenied,
            "上游账号无权执行此请求",
        ),
        CodexFailureCategory::Timeout => (ProviderErrorKind::Timeout, "上游响应超时"),
        CodexFailureCategory::Unavailable => (ProviderErrorKind::Unavailable, "上游服务暂不可用"),
        CodexFailureCategory::Transport => (ProviderErrorKind::Transport, "上游返回了非预期响应"),
    }
}

pub(super) const fn upstream_send_state(phase: CodexUpstreamSendPhase) -> UpstreamSendState {
    match phase {
        CodexUpstreamSendPhase::BeforePayload => UpstreamSendState::NotSent,
        CodexUpstreamSendPhase::AfterPayload => UpstreamSendState::Sent,
        CodexUpstreamSendPhase::Ambiguous => UpstreamSendState::Ambiguous,
    }
}

fn account_failure(failure: &CodexUpstreamFailure) -> Option<CodexAccountFailure> {
    let retry_after_seconds = failure.retry_after_seconds;
    match failure.category() {
        CodexFailureCategory::CredentialExpired => Some(CodexAccountFailure::CredentialExpired),
        CodexFailureCategory::IdentityVerificationRequired => {
            Some(CodexAccountFailure::IdentityVerificationRequired)
        }
        CodexFailureCategory::Banned => Some(CodexAccountFailure::Banned),
        CodexFailureCategory::UsageLimitExhausted => {
            let window = failure.account_usage_limit();
            Some(CodexAccountFailure::UsageLimitExhausted {
                reset_at: window.reset_at,
                window_minutes: window.minutes,
            })
        }
        CodexFailureCategory::RateLimited => Some(CodexAccountFailure::RateLimited {
            retry_after: retry_after_seconds.map(Duration::from_secs),
        }),
        CodexFailureCategory::QuotaExhausted => Some(CodexAccountFailure::QuotaExhausted),
        CodexFailureCategory::SpendLimitExceeded => Some(CodexAccountFailure::SpendLimitExceeded),
        CodexFailureCategory::CloudflareChallenge => {
            Some(CodexAccountFailure::CloudflareChallenge {
                retry_after: retry_after_seconds.map(Duration::from_secs),
            })
        }
        CodexFailureCategory::CloudflarePathBlocked => {
            Some(CodexAccountFailure::CloudflarePathBlocked)
        }
        CodexFailureCategory::ModelUnsupported
        | CodexFailureCategory::TurnRateLimited
        | CodexFailureCategory::ToolRateLimited
        | CodexFailureCategory::InvalidRequest
        | CodexFailureCategory::PermissionDenied
        | CodexFailureCategory::Timeout
        | CodexFailureCategory::CapacityUnavailable
        | CodexFailureCategory::FlexUnavailable
        | CodexFailureCategory::Unavailable
        | CodexFailureCategory::Transport => None,
    }
}

pub(super) fn websocket_send_state(error: &CodexWebSocketExchangeError) -> UpstreamSendState {
    match error.classified() {
        CodexWebSocketExchangeError::ContinuationUnavailable {
            source: Some(source),
            ..
        } => websocket_send_state(source),
        CodexWebSocketExchangeError::Outbound(_)
        | CodexWebSocketExchangeError::InvalidRequest(_)
        | CodexWebSocketExchangeError::Connect { .. }
        | CodexWebSocketExchangeError::ConnectTimeout { .. }
        | CodexWebSocketExchangeError::OriginCircuitOpen
        | CodexWebSocketExchangeError::OriginHalfOpenBusy
        | CodexWebSocketExchangeError::SharedConnectFailed
        | CodexWebSocketExchangeError::SendNotStarted
        | CodexWebSocketExchangeError::MessageTooLarge
        | CodexWebSocketExchangeError::ContinuationUnavailable { .. } => UpstreamSendState::NotSent,
        CodexWebSocketExchangeError::Upstream(_)
        | CodexWebSocketExchangeError::ConnectionLimitReached(_)
        | CodexWebSocketExchangeError::InvalidSse(_)
        | CodexWebSocketExchangeError::UnexpectedBinaryEvent => UpstreamSendState::Sent,
        CodexWebSocketExchangeError::Transport(_)
        | CodexWebSocketExchangeError::PostSendAmbiguous { .. }
        | CodexWebSocketExchangeError::SendTimeout { .. }
        | CodexWebSocketExchangeError::ClosedBeforeTerminal(_)
        | CodexWebSocketExchangeError::StreamEndedBeforeTerminal { .. }
        | CodexWebSocketExchangeError::ReceiveIdleTimeout { .. }
        | CodexWebSocketExchangeError::ReusedConnectionDiedBeforeFirstEvent { .. } => {
            UpstreamSendState::Ambiguous
        }
        CodexWebSocketExchangeError::ConnectionObserved { .. } => {
            unreachable!("classified websocket errors never retain observation wrappers")
        }
    }
}

pub(super) fn websocket_error_kind(error: &CodexWebSocketExchangeError) -> ProviderErrorKind {
    match error.classified() {
        CodexWebSocketExchangeError::Outbound(error) => error.kind(),
        CodexWebSocketExchangeError::MessageTooLarge => ProviderErrorKind::MessageTooBig,
        CodexWebSocketExchangeError::InvalidRequest(_)
        | CodexWebSocketExchangeError::InvalidSse(_)
        | CodexWebSocketExchangeError::UnexpectedBinaryEvent => ProviderErrorKind::Protocol,
        CodexWebSocketExchangeError::ConnectTimeout { .. }
        | CodexWebSocketExchangeError::SendTimeout { .. }
        | CodexWebSocketExchangeError::ReceiveIdleTimeout { .. } => ProviderErrorKind::Timeout,
        CodexWebSocketExchangeError::OriginCircuitOpen
        | CodexWebSocketExchangeError::OriginHalfOpenBusy
        | CodexWebSocketExchangeError::SharedConnectFailed
        | CodexWebSocketExchangeError::ContinuationUnavailable { .. } => {
            ProviderErrorKind::Unavailable
        }
        CodexWebSocketExchangeError::Upstream(_) => ProviderErrorKind::Unavailable,
        CodexWebSocketExchangeError::ConnectionLimitReached(_) => ProviderErrorKind::RateLimited,
        CodexWebSocketExchangeError::Transport(_)
        | CodexWebSocketExchangeError::SendNotStarted
        | CodexWebSocketExchangeError::Connect { .. }
        | CodexWebSocketExchangeError::StreamEndedBeforeTerminal { .. }
        | CodexWebSocketExchangeError::ReusedConnectionDiedBeforeFirstEvent { .. } => {
            ProviderErrorKind::Transport
        }
        // live 流可能包在 PostSendAmbiguous 中；RFC 6455 close 1009 是请求过大
        CodexWebSocketExchangeError::ClosedBeforeTerminal(_)
        | CodexWebSocketExchangeError::PostSendAmbiguous { .. } => {
            if error.message_too_big_close() {
                ProviderErrorKind::MessageTooBig
            } else {
                ProviderErrorKind::Transport
            }
        }
        CodexWebSocketExchangeError::ConnectionObserved { .. } => {
            unreachable!("classified websocket errors never retain observation wrappers")
        }
    }
}

pub(super) fn provider_error(
    kind: ProviderErrorKind,
    send_state: UpstreamSendState,
) -> ProviderError {
    ProviderError::new(kind, send_state)
}

/// 账号代理覆盖所有 HTTP 目的地。只有到代理的 TCP 拨号失败可排除整个入口；
/// SOCKS 握手和 CONNECT 隧道返回的错误均不能证明入口不可达
fn http_proxy_dial_failed(error: &reqwest::Error) -> bool {
    use hyper_util::client::legacy::connect::{HttpConnector, proxy::SocksV5};
    use std::error::Error;
    use tower_service::Service;

    type TcpError = <HttpConnector as Service<hyper::Uri>>::Error;
    type SocksError = <SocksV5<HttpConnector> as Service<hyper::Uri>>::Error;
    let mut source = error.source();
    while let Some(cause) = source {
        let dial =
            cause
                .downcast_ref::<TcpError>()
                .or_else(|| match cause.downcast_ref::<SocksError>() {
                    Some(SocksError::Inner(dial)) => Some(dial),
                    _ => None,
                });
        if let Some(dial) = dial {
            return dial
                .source()
                .and_then(|inner| inner.downcast_ref::<std::io::Error>())
                .is_some_and(|io| {
                    matches!(
                        io.kind(),
                        std::io::ErrorKind::ConnectionRefused
                            | std::io::ErrorKind::TimedOut
                            | std::io::ErrorKind::NetworkUnreachable
                            | std::io::ErrorKind::HostUnreachable
                    )
                });
        }
        source = cause.source();
    }
    false
}

/// 只恢复明确未发送的 HTTP 建连失败；TLS 协议、证书及配置错误不反复尝试同一路径
fn transient_http_connect(error: &reqwest::Error) -> bool {
    if !error.is_connect() || error.is_builder() {
        return false;
    }
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        // 优先识别 native-tls 包装的网络错误，OpenSSL 握手 EOF 没有底层错误时才匹配文本
        if let Some(tls) = cause.downcast_ref::<native_tls::Error>() {
            return match cause.source() {
                Some(source) => source
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(transient_connect_io),
                None => tls.to_string() == "unexpected EOF",
            };
        }
        if cause.is::<rustls::Error>() {
            return false;
        }
        if let Some(io) = cause.downcast_ref::<std::io::Error>()
            && matches!(
                io.kind(),
                std::io::ErrorKind::PermissionDenied
                    | std::io::ErrorKind::InvalidInput
                    | std::io::ErrorKind::InvalidData
            )
        {
            return false;
        }
        source = cause.source();
    }
    true
}
