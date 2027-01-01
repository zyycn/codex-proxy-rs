//! Responses WebSocket pre-send/post-send 与 pool/breaker 编排

use std::{
    future::Future,
    time::{Duration, Instant},
};

use gateway_core::engine::response_control::{InFlightInterruptPolicy, ResponseControl};
use tokio::{
    sync::oneshot,
    time::{Instant as TokioInstant, timeout_at},
};

use super::{
    breaker::{
        WebSocketOriginBreaker, WebSocketOriginBreakerDecision, WebSocketOriginBreakerPermit,
    },
    continuation::{Prefix, WebSocketContinuationState},
    error::CodexWebSocketExchangeError,
    exchange::{
        CodexWebSocketStreamingExchange, WebSocketStreamPoolReturn, stream_websocket_response,
    },
    handshake::{connect_pumped_websocket, websocket_connection_metadata},
    model::{
        CodexWebSocketConnection, CodexWebSocketRequest, PreviousResponseUnavailableReason,
        ResponseCreateOpening, WebSocketContinuationRequirement,
    },
    pool::{
        self, CodexWebSocketPool, CodexWebSocketPoolKey, PooledWebSocketConnection,
        WebSocketPoolAcquire, WebSocketPoolBypassReason, WebSocketPoolConnectLease,
        WebSocketPoolConnectOutcome, WebSocketPoolDecision, WebSocketPoolLease,
    },
    progress::OpeningProgress,
    pump::{PumpLogContext, PumpedWebSocket, transport_metric_reason},
};
use crate::transport::protocol::responses::CodexResponsesRequest;

/// WebSocket 快路径的控制流结果；预算未命中不代表连接失败
pub(crate) enum WebSocketFastPath<T> {
    /// 在前台预算内获得结果
    Ready(T),
    /// 前台停止等待；池化 opening 可以继续在后台完成
    Missed,
}

/// 尚未发送 `response.create` 的 WebSocket
/// 只有该类型可以安全切换到 HTTP
pub(crate) struct PreparedWebSocket {
    connection: PooledWebSocketConnection,
    binding: PoolBinding,
    connect_elapsed: Option<Duration>,
    decision_wait_elapsed: Duration,
    stream_idle_timeout: Option<Duration>,
}

enum PoolBinding {
    Unpooled,
    Remote,
    Pooled {
        lease: Box<WebSocketPoolLease>,
        reused: bool,
        decision: WebSocketPoolDecision,
    },
}

impl PoolBinding {
    fn decision(&self) -> Option<WebSocketPoolDecision> {
        match self {
            Self::Unpooled => None,
            Self::Remote => Some(WebSocketPoolDecision::reuse()),
            Self::Pooled { decision, .. } => Some(*decision),
        }
    }

    fn reused(&self) -> bool {
        matches!(self, Self::Remote | Self::Pooled { reused: true, .. })
    }

    fn into_parts(
        self,
    ) -> (
        Option<WebSocketPoolLease>,
        bool,
        Option<WebSocketPoolDecision>,
    ) {
        match self {
            Self::Unpooled => (None, false, None),
            Self::Remote => (None, true, Some(WebSocketPoolDecision::reuse())),
            Self::Pooled {
                lease,
                reused,
                decision,
            } => (Some(*lease), reused, Some(decision)),
        }
    }
}

impl PreparedWebSocket {
    /// 只有获得物理连接的独占租约后，才能使用其上一轮前缀
    pub(crate) fn prepare_continuation(
        &mut self,
        request: Option<&mut CodexResponsesRequest>,
        prefix: &mut Option<Vec<serde_json::Value>>,
        defer_failed_continuation: bool,
    ) {
        let continuation = &mut self.connection.continuation;
        if let Some(request) = request
            && matches!(self.binding, PoolBinding::Pooled { .. })
        {
            *continuation = std::mem::take(continuation).begin_http_request(request, prefix);
        } else {
            continuation.begin_websocket_request(defer_failed_continuation);
        }
    }

    pub(crate) fn max_message_bytes(&self) -> Option<usize> {
        self.connection.metadata.max_message_bytes
    }

    /// 本地预检拒绝后先释放连接和池租约，再开始其他传输
    pub(crate) async fn discard(self) {
        let (lease, _, _) = self.binding.into_parts();
        let websocket = self.connection.websocket;
        let observation = websocket.observation().with_exit_reason("request_not_sent");
        discard_connection(websocket, lease, observation).await;
    }

    pub(crate) fn pool_decision(&self) -> Option<WebSocketPoolDecision> {
        self.binding.decision()
    }

    pub(crate) fn reused(&self) -> bool {
        self.binding.reused()
    }

    pub(crate) fn connect_elapsed(&self) -> Option<Duration> {
        self.connect_elapsed
    }

    pub(crate) fn decision_wait_elapsed(&self) -> Duration {
        self.decision_wait_elapsed
    }
}

/// 只建立或租用 WebSocket，不发送 payload
pub(crate) async fn prepare_response_create_request_with_pool(
    request: &ResponseCreateOpening,
    pool: Option<(
        &CodexWebSocketPool,
        Option<CodexWebSocketPoolKey>,
        Option<&gateway_core::lifecycle::CancellationToken>,
    )>,
    breaker: &WebSocketOriginBreaker,
    origin_key: &str,
    fast_path_budget: Option<Duration>,
    require_pool: bool,
    http_history: Option<&CodexResponsesRequest>,
) -> Result<WebSocketFastPath<PreparedWebSocket>, CodexWebSocketExchangeError> {
    let decision_started_at = Instant::now();
    let Some((pool, Some(key), downstream_cancellation)) = pool else {
        if require_pool || !request.continuation.permits_fresh_connection() {
            return Err(continuation_unavailable(
                PreviousResponseUnavailableReason::PoolUnavailable,
            ));
        }
        let unpooled = pool.map(|(pool, _, _)| pool);
        return prepare_unpooled_websocket(
            request,
            breaker,
            origin_key,
            fast_path_budget,
            unpooled.map_or(
                Some(pool::DEFAULT_STREAM_IDLE_TIMEOUT),
                CodexWebSocketPool::stream_idle_timeout,
            ),
            decision_started_at,
            unpooled,
        )
        .await;
    };

    let required_response_id = match &request.continuation {
        WebSocketContinuationRequirement::ConnectionLocal { response_id } => {
            Some(response_id.as_str())
        }
        WebSocketContinuationRequirement::NewChain
        | WebSocketContinuationRequirement::Persisted { .. }
        | WebSocketContinuationRequirement::ExternalUnknown { .. } => None,
    };
    let expected = if let (Some(id), Some(relay)) = (required_response_id, pool.relay.as_ref()) {
        let Some(previous) = request
            .socket_attempt
            .as_ref()
            .and_then(|attempt| attempt.previous.as_ref())
        else {
            return Err(continuation_unavailable(
                PreviousResponseUnavailableReason::ReusedConnectionLost,
            ));
        };
        if previous.instance != relay.instance_id() {
            let connection =
                super::relay::open(pool, &key, request, previous, id, downstream_cancellation)
                    .await
                    .map_err(|_| {
                        continuation_unavailable(
                            PreviousResponseUnavailableReason::ReusedConnectionLost,
                        )
                    })?;
            return Ok(WebSocketFastPath::Ready(PreparedWebSocket {
                connection,
                binding: PoolBinding::Remote,
                connect_elapsed: None,
                decision_wait_elapsed: decision_started_at.elapsed(),
                stream_idle_timeout: pool.stream_idle_timeout(),
            }));
        }
        Some(previous)
    } else {
        None
    };
    let search = request.codex_search_declared == Some(true);
    let proxy = request.connection.outbound_proxy.as_ref();
    let acquired = if let Some(history) = http_history
        && downstream_cancellation.is_none()
        && (history.fresh_http_history || Prefix::can_route(history))
    {
        pool.acquire_http(key, history, search, proxy).await
    } else {
        let target = required_response_id.map_or(pool::PoolTarget::Standard, |response_id| {
            pool::PoolTarget::Continuation {
                response_id,
                expected,
            }
        });
        pool.acquire(&key, target, search, proxy, downstream_cancellation)
            .await
    };
    match acquired {
        WebSocketPoolAcquire::Reused { connection, lease } => {
            if let WebSocketContinuationRequirement::ConnectionLocal { response_id } =
                &request.continuation
                && connection.continuation.latest_response_id() != Some(response_id.as_str())
            {
                lease.put(*connection).await;
                return Err(continuation_unavailable(
                    PreviousResponseUnavailableReason::LatestResponseMismatch,
                ));
            }
            Ok(WebSocketFastPath::Ready(PreparedWebSocket {
                connection: *connection,
                binding: PoolBinding::Pooled {
                    lease: Box::new(lease),
                    reused: true,
                    decision: WebSocketPoolDecision::reuse(),
                },
                connect_elapsed: None,
                decision_wait_elapsed: decision_started_at.elapsed(),
                stream_idle_timeout: pool.stream_idle_timeout(),
            }))
        }
        WebSocketPoolAcquire::Connect(connect_lease) => {
            if !request.continuation.permits_fresh_connection() {
                connect_lease.failed().await;
                return Err(continuation_unavailable(
                    PreviousResponseUnavailableReason::FreshConnectionRequired,
                ));
            }
            prepare_pooled_websocket(
                request,
                pool,
                connect_lease,
                breaker,
                origin_key,
                fast_path_budget,
                decision_started_at,
            )
            .await
        }
        WebSocketPoolAcquire::Wait(waiter) => {
            if require_pool || !request.continuation.permits_fresh_connection() {
                return Err(continuation_unavailable(
                    PreviousResponseUnavailableReason::ConnectionBusy,
                ));
            }
            match wait_for_shared_connect(waiter, fast_path_budget).await {
                WebSocketFastPath::Missed => Ok(WebSocketFastPath::Missed),
                WebSocketFastPath::Ready(WebSocketPoolConnectOutcome::Ready) => Err(
                    continuation_unavailable(PreviousResponseUnavailableReason::ConnectionBusy),
                ),
                WebSocketFastPath::Ready(
                    WebSocketPoolConnectOutcome::Failed | WebSocketPoolConnectOutcome::Pending,
                ) => Err(CodexWebSocketExchangeError::SharedConnectFailed),
            }
        }
        WebSocketPoolAcquire::ContinuationLost(observation) => Err(continuation_unavailable(
            PreviousResponseUnavailableReason::ReusedConnectionLost,
        )
        .with_connection_observation(observation)),
        WebSocketPoolAcquire::Bypass(reason) => Err(bypass_unavailable_error(reason)),
    }
}

async fn prepare_unpooled_websocket(
    request: &ResponseCreateOpening,
    breaker: &WebSocketOriginBreaker,
    origin_key: &str,
    fast_path_budget: Option<Duration>,
    stream_idle_timeout: Option<Duration>,
    decision_started_at: Instant,
    capacity_pool: Option<&CodexWebSocketPool>,
) -> Result<WebSocketFastPath<PreparedWebSocket>, CodexWebSocketExchangeError> {
    let proxy_permit = if let Some(pool) = capacity_pool {
        pool.acquire_proxy_capacity(request.connection.outbound_proxy.as_ref(), None)
            .await?
    } else {
        None
    };
    let permit = acquire_breaker_permit(breaker, origin_key, fast_path_budget.is_some())?;
    let context = pump_log_context_from_connection(&request.connection);
    let connected =
        connect_with_budget(&request.connection, fast_path_budget, context, proxy_permit).await;
    let connected = match connected {
        Ok(WebSocketFastPath::Ready(connection)) => Ok(connection),
        Ok(WebSocketFastPath::Missed) => {
            if let Some(permit) = permit {
                permit.fast_timeout();
            }
            return Ok(WebSocketFastPath::Missed);
        }
        Err(error) => Err(error),
    };
    let (connection, connect_elapsed) = finish_breaker_attempt(permit, connected)?;
    Ok(WebSocketFastPath::Ready(PreparedWebSocket {
        connection,
        binding: PoolBinding::Unpooled,
        connect_elapsed: Some(connect_elapsed),
        decision_wait_elapsed: decision_started_at.elapsed(),
        stream_idle_timeout,
    }))
}

async fn prepare_pooled_websocket(
    request: &ResponseCreateOpening,
    pool: &CodexWebSocketPool,
    connect_lease: WebSocketPoolConnectLease,
    breaker: &WebSocketOriginBreaker,
    origin_key: &str,
    fast_path_budget: Option<Duration>,
    decision_started_at: Instant,
) -> Result<WebSocketFastPath<PreparedWebSocket>, CodexWebSocketExchangeError> {
    let permit = match acquire_breaker_permit(breaker, origin_key, fast_path_budget.is_some()) {
        Ok(permit) => permit,
        Err(error) => {
            connect_lease.failed().await;
            return Err(error);
        }
    };
    let mut waiter = start_pooled_websocket_connect(
        request.connection.clone(),
        pool.clone(),
        connect_lease,
        permit,
        fast_path_budget.is_some(),
    );
    match waiter.wait(fast_path_budget).await? {
        WebSocketFastPath::Ready(handoff) => Ok(WebSocketFastPath::Ready(PreparedWebSocket {
            connection: *handoff.connection,
            binding: PoolBinding::Pooled {
                lease: Box::new(handoff.lease),
                reused: false,
                decision: WebSocketPoolDecision::new(),
            },
            connect_elapsed: Some(handoff.connect_elapsed),
            decision_wait_elapsed: decision_started_at.elapsed(),
            stream_idle_timeout: pool.stream_idle_timeout(),
        })),
        WebSocketFastPath::Missed => Ok(WebSocketFastPath::Missed),
    }
}

struct PooledWebSocketConnectWaiter {
    progress: OpeningProgress,
    receiver: oneshot::Receiver<Result<PooledWebSocketHandoff, CodexWebSocketExchangeError>>,
}

struct PooledWebSocketHandoff {
    connection: Box<PooledWebSocketConnection>,
    lease: WebSocketPoolLease,
    connect_elapsed: Duration,
}

impl PooledWebSocketConnectWaiter {
    async fn wait(
        &mut self,
        fast_path_budget: Option<Duration>,
    ) -> Result<WebSocketFastPath<PooledWebSocketHandoff>, CodexWebSocketExchangeError> {
        let received =
            match wait_for_fast_path(&self.progress, fast_path_budget, &mut self.receiver).await {
                WebSocketFastPath::Ready(received) => received,
                WebSocketFastPath::Missed => {
                    // 熔断许可仍归后台 opening 持有，前台停止等待不等于建连失败
                    return Ok(WebSocketFastPath::Missed);
                }
            };
        received
            .map_err(|_| CodexWebSocketExchangeError::SharedConnectFailed)?
            .map(WebSocketFastPath::Ready)
    }
}

fn start_pooled_websocket_connect(
    connection: CodexWebSocketConnection,
    pool: CodexWebSocketPool,
    mut connect_lease: WebSocketPoolConnectLease,
    permit: Option<WebSocketOriginBreakerPermit>,
    fast_path: bool,
) -> PooledWebSocketConnectWaiter {
    let proxy_permit = connect_lease.take_proxy_permit();
    let task_key = connect_lease.key().clone();
    let progress = connect_lease.progress.clone();
    let started_at = progress.started_at;
    let cancellation = connect_lease.cancellation_token();
    let context = PumpLogContext::new(
        Some(task_key.account_id().to_owned()),
        Some(task_key.conversation_id_hash()),
    );
    let (sender, receiver) = oneshot::channel();
    pool.spawn_connect_task(async move {
        let connected = tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                if let Some(permit) = permit { permit.cancel(); }
                let _ = sender.send(Err(CodexWebSocketExchangeError::SharedConnectFailed));
                connect_lease.failed().await;
                tracing::info!(
                    account_id = task_key.account_id(),
                    conversation_id_hash = task_key.conversation_id_hash(),
                    ws_preconnect_duration_ms = duration_millis_u64(started_at.elapsed()),
                    ws_preconnect_outcome = "cancelled",
                    "WebSocket pool connect finished"
                );
                return;
            }
            result = connect_websocket_connection(&connection, context, fast_path, &connect_lease.progress, proxy_permit) => result,
        };
        match finish_breaker_attempt(permit, connected) {
            Ok((connection, connect_elapsed)) => {
                match connect_lease.connected_reserved(connection).await {
                    Ok((connection, lease)) => {
                        let handoff = PooledWebSocketHandoff {
                            connection,
                            lease,
                            connect_elapsed,
                        };
                        let foreground_waiting = match sender.send(Ok(handoff)) {
                            Ok(()) => true,
                            Err(Ok(handoff)) => {
                                handoff.lease.put(*handoff.connection).await;
                                false
                            }
                            Err(Err(_)) => false,
                        };
                        tracing::info!(
                            account_id = task_key.account_id(),
                            conversation_id_hash = task_key.conversation_id_hash(),
                            ws_preconnect_duration_ms = duration_millis_u64(connect_elapsed),
                            foreground_waiting,
                            ws_preconnect_outcome = "ready",
                            "WebSocket pool connect finished"
                        );
                    }
                    Err(connection) => {
                        connection.websocket.abort_and_wait().await;
                        let _ = sender.send(Err(continuation_unavailable(
                            PreviousResponseUnavailableReason::PoolUnavailable,
                        )));
                        tracing::info!(
                            account_id = task_key.account_id(),
                            conversation_id_hash = task_key.conversation_id_hash(),
                            ws_preconnect_duration_ms = duration_millis_u64(connect_elapsed),
                            ws_preconnect_outcome = "rejected",
                            "WebSocket pool connect finished"
                        );
                    }
                }
            }
            Err(error) => {
                let connection_exit_reason = opening_failure_reason(&error);
                let error_message = error.to_string();
                // 先交付 opening 原始错误，避免连接池清理侵占前台 fast-path 预算
                let foreground_waiting = sender.send(Err(error)).is_ok();
                connect_lease.failed().await;
                tracing::warn!(
                    account_id = task_key.account_id(),
                    conversation_id_hash = task_key.conversation_id_hash(),
                    ws_preconnect_duration_ms = duration_millis_u64(started_at.elapsed()),
                    foreground_waiting,
                    connection_exit_reason,
                    error = %error_message,
                    ws_preconnect_outcome = "failed",
                    "WebSocket pool connect finished"
                );
            }
        }
    });
    PooledWebSocketConnectWaiter { progress, receiver }
}

fn opening_failure_reason(error: &CodexWebSocketExchangeError) -> &'static str {
    match error.classified() {
        CodexWebSocketExchangeError::InvalidRequest(_) => "request_build_failure",
        CodexWebSocketExchangeError::Connect { source: error, .. }
        | CodexWebSocketExchangeError::Transport(error) => transport_metric_reason(error),
        CodexWebSocketExchangeError::ConnectTimeout { .. } => "connect_timeout",
        CodexWebSocketExchangeError::Upstream(_) => "upgrade_rejected",
        CodexWebSocketExchangeError::OriginCircuitOpen
        | CodexWebSocketExchangeError::OriginHalfOpenBusy => "connect_suppressed",
        CodexWebSocketExchangeError::SharedConnectFailed => "shared_connect_failed",
        _ => "connect_failure",
    }
}

fn duration_millis_u64(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis())
        .unwrap_or(u64::MAX)
        .max(1)
}

/// 非池化建连的 pump 日志上下文：从业务头提取账号归属（会话 hash 只有池 key 才有）
fn pump_log_context_from_connection(connection: &CodexWebSocketConnection) -> PumpLogContext {
    let account_id = connection
        .headers()
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("chatgpt-account-id"))
        .map(|(_, value)| value.clone());
    PumpLogContext::new(account_id, None)
}

async fn connect_with_budget(
    connection: &CodexWebSocketConnection,
    fast_path_budget: Option<Duration>,
    context: PumpLogContext,
    proxy_permit: Option<pool::ProxyConnectionPermit>,
) -> Result<WebSocketFastPath<(PooledWebSocketConnection, Duration)>, CodexWebSocketExchangeError> {
    let progress = OpeningProgress::new();
    match wait_for_fast_path(
        &progress,
        fast_path_budget,
        connect_websocket_connection(
            connection,
            context,
            fast_path_budget.is_some(),
            &progress,
            proxy_permit,
        ),
    )
    .await
    {
        WebSocketFastPath::Ready(connected) => connected.map(WebSocketFastPath::Ready),
        WebSocketFastPath::Missed => Ok(WebSocketFastPath::Missed),
    }
}

async fn connect_websocket_connection(
    connection: &CodexWebSocketConnection,
    context: PumpLogContext,
    fast_path: bool,
    progress: &OpeningProgress,
    proxy_permit: Option<pool::ProxyConnectionPermit>,
) -> Result<(PooledWebSocketConnection, Duration), CodexWebSocketExchangeError> {
    let started_at = Instant::now();
    let (websocket, response) =
        connect_pumped_websocket(connection, context, fast_path, progress, proxy_permit).await?;
    Ok((
        PooledWebSocketConnection {
            websocket,
            metadata: websocket_connection_metadata(&response, connection),
            continuation: WebSocketContinuationState::default(),
            created_at: tokio::time::Instant::now(),
            lifetime: pool::CodexWebSocketPoolConfig::default().into(),
            initial_search_declared: None,
        },
        started_at.elapsed(),
    ))
}

fn acquire_breaker_permit(
    breaker: &WebSocketOriginBreaker,
    origin_key: &str,
    allow_http_fallback: bool,
) -> Result<Option<WebSocketOriginBreakerPermit>, CodexWebSocketExchangeError> {
    if !allow_http_fallback {
        return Ok(None);
    }
    match breaker.try_acquire(origin_key) {
        WebSocketOriginBreakerDecision::Allowed(permit) => Ok(Some(permit)),
        WebSocketOriginBreakerDecision::Open => Err(CodexWebSocketExchangeError::OriginCircuitOpen),
        WebSocketOriginBreakerDecision::HalfOpenBusy => {
            Err(CodexWebSocketExchangeError::OriginHalfOpenBusy)
        }
    }
}

fn finish_breaker_attempt(
    permit: Option<WebSocketOriginBreakerPermit>,
    connected: Result<(PooledWebSocketConnection, Duration), CodexWebSocketExchangeError>,
) -> Result<(PooledWebSocketConnection, Duration), CodexWebSocketExchangeError> {
    let Some(permit) = permit else {
        return connected;
    };
    match connected {
        Ok(connection) => {
            permit.succeed();
            Ok(connection)
        }
        Err(error)
            if matches!(error, CodexWebSocketExchangeError::Outbound(_))
                || crate::transport::connection::is_admission_failure(&error) =>
        {
            permit.cancel();
            Err(error)
        }
        Err(CodexWebSocketExchangeError::Upstream(upstream)) if upstream.status_code < 500 => {
            // 账号或请求级 opening 响应证明 origin 可达，不得污染 transport 熔断器
            permit.succeed();
            Err(CodexWebSocketExchangeError::Upstream(upstream))
        }
        Err(error) => {
            permit.fail();
            Err(error)
        }
    }
}

async fn wait_for_shared_connect(
    waiter: pool::WebSocketPoolConnectWaiter,
    fast_path_budget: Option<Duration>,
) -> WebSocketFastPath<WebSocketPoolConnectOutcome> {
    wait_for_fast_path(&waiter.progress.clone(), fast_path_budget, waiter.wait()).await
}

// 同一次 opening 的所有等待者共享截止时间
async fn wait_for_fast_path<F: Future>(
    progress: &OpeningProgress,
    budget: Option<Duration>,
    future: F,
) -> WebSocketFastPath<F::Output> {
    let Some(budget) = budget else {
        return WebSocketFastPath::Ready(future.await);
    };
    // 只在原定期限到达时检查进展，避免每个握手分片唤醒全部等待者
    tokio::pin!(future);
    while let Some(deadline) = progress.deadline(budget) {
        if deadline <= TokioInstant::now() {
            break;
        }
        if let Ok(value) = timeout_at(deadline, &mut future).await {
            return WebSocketFastPath::Ready(value);
        }
    }
    WebSocketFastPath::Missed
}

fn bypass_unavailable_error(reason: WebSocketPoolBypassReason) -> CodexWebSocketExchangeError {
    match reason {
        WebSocketPoolBypassReason::Busy => {
            continuation_unavailable(PreviousResponseUnavailableReason::ConnectionBusy)
        }
        WebSocketPoolBypassReason::Closed | WebSocketPoolBypassReason::Cap => {
            continuation_unavailable(PreviousResponseUnavailableReason::PoolUnavailable)
        }
        WebSocketPoolBypassReason::ContinuationNotFound => {
            continuation_unavailable(PreviousResponseUnavailableReason::FreshConnectionRequired)
        }
    }
}

fn continuation_unavailable(
    reason: PreviousResponseUnavailableReason,
) -> CodexWebSocketExchangeError {
    CodexWebSocketExchangeError::ContinuationUnavailable {
        reason,
        source: None,
    }
}

pub(crate) async fn execute_prepared_response_create_request_stream(
    request: CodexWebSocketRequest,
    generate: bool,
    prepared: PreparedWebSocket,
    response_control: Option<(&ResponseControl, InFlightInterruptPolicy)>,
    trace: gateway_core::diagnostics::TraceContext,
) -> Result<CodexWebSocketStreamingExchange, CodexWebSocketExchangeError> {
    // 每轮都按本次请求检查，覆盖本地复用和委托原节点发送
    if let Err(error) = request.connection().ensure_outbound() {
        prepared.discard().await;
        return Err(error);
    }
    let PreparedWebSocket {
        connection,
        binding,
        stream_idle_timeout,
        ..
    } = prepared;
    let (lease, reused, pool_decision) = binding.into_parts();
    let PooledWebSocketConnection {
        mut websocket,
        metadata,
        continuation,
        created_at,
        lifetime,
        initial_search_declared,
    } = connection;
    trace.record("upstream.connection", serde_json::json!({
        "connectionId": websocket.connection_id().to_string(), "reused": reused,
        "pool": pool_decision.map_or("unpooled", WebSocketPoolDecision::kind),
        "status": metadata.diagnostics.status_code,
        "upstreamRequestId": metadata.diagnostics.request_id,
        "headers": gateway_core::diagnostics::diagnostic_headers(metadata.diagnostics.trace_headers.iter().map(|(name, value)| (name.as_str(), value.as_str()))),
    }));
    trace.capture_request("upstream.request.body", request.payload_text().as_bytes());
    let permits_fresh_connection = request.continuation().permits_fresh_connection();
    match websocket.upload(request.payload_text).await {
        Ok(super::control::UploadOutcome::Flushed) => {
            trace.record("upstream.payload.sent", serde_json::json!({}));
        }
        Ok(super::control::UploadOutcome::InterruptedWithReply) => {
            trace.record(
                "upstream.upload.interrupted",
                serde_json::json!({"connectionId": websocket.connection_id().to_string()}),
            );
        }
        Err(error) => {
            let not_started = matches!(error, CodexWebSocketExchangeError::SendNotStarted);
            let observation = websocket.observation();
            let observation = if observation.exit_reason() == "running" {
                observation.with_exit_reason("outbound_transport_error")
            } else {
                observation
            };
            trace.record("upstream.send.failed", serde_json::json!({
                "phase": "websocket_payload", "sendState": if not_started { "not_sent" } else { "ambiguous" },
                "failureReason": error.transport_failure_reason().unwrap_or(observation.exit_reason()),
                "connectionId": observation.connection_id().to_string(),
                "connectionAgeMs": observation.age_ms(),
                "connectionIdleMs": observation.idle_ms(),
                "reused": reused,
            }));
            discard_connection(websocket, lease, observation.clone()).await;
            let error = if not_started {
                if permits_fresh_connection {
                    error
                } else {
                    continuation_unavailable(
                        PreviousResponseUnavailableReason::ReusedConnectionLost,
                    )
                }
            } else {
                post_send_ambiguous(error)
            };
            return Err(error.with_connection_observation(observation));
        }
    }
    let connection_local_available =
        websocket.remote.is_some() || (lease.is_some() && !websocket.is_closed());
    if let Some(lease) = &lease {
        websocket.next_location = lease.next_location(websocket.connection_id());
    }
    let socket_location = websocket.next_location.clone();
    let pool_return = lease.map(|lease| WebSocketStreamPoolReturn {
        lease,
        reused,
        created_at,
        lifetime,
        initial_search_declared: initial_search_declared
            .unwrap_or(request.opening.codex_search_declared.unwrap_or(false)),
    });
    websocket.bind_control(response_control, request.opening.connection.egress);
    let mut exchange = stream_websocket_response(
        websocket,
        metadata,
        (pool_return, continuation),
        generate,
        stream_idle_timeout,
        trace,
        response_control
            .and_then(|(control, _)| control.connection_cancellation())
            .cloned(),
    )
    .await?;
    exchange.socket_location = socket_location;
    exchange.pool_decision = pool_decision;
    exchange.connection_local_continuation = connection_local_available;
    Ok(exchange)
}

async fn discard_connection(
    websocket: PumpedWebSocket,
    lease: Option<WebSocketPoolLease>,
    observation: super::pump::WebSocketConnectionObservation,
) {
    if let Some(lease) = lease {
        lease.discard_with_observation(observation).await;
    }
    websocket.abort_and_wait().await;
}

pub(crate) fn post_send_ambiguous(
    error: CodexWebSocketExchangeError,
) -> CodexWebSocketExchangeError {
    match error {
        error @ CodexWebSocketExchangeError::Upstream(_)
        | error @ CodexWebSocketExchangeError::PostSendAmbiguous { .. } => error,
        error => CodexWebSocketExchangeError::PostSendAmbiguous {
            message: error.to_string(),
            source: Some(Box::new(error)),
        },
    }
}
