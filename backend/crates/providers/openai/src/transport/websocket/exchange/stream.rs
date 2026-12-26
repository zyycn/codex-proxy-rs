//! 流式 WebSocket exchange 与连接回收

use std::{sync::Arc, time::Duration};

use crate::transport::response_stream::{ResponseChunk, ResponseStream};
use gateway_core::diagnostics::{TraceContext, diagnostic_json};
use gateway_core::engine::response_control::{InFlightInterruptPolicy, ResponseControl};
use serde_json::json;
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::super::{
    continuation::WebSocketContinuationState,
    pool::{CodexWebSocketConnectionMetadata, PooledWebSocketConnection, WebSocketPoolLease},
    pump::{
        PumpExitReason, PumpedWebSocket, WebSocketConnectionObservation, transport_metric_reason,
    },
};
use super::io::{next_websocket_message, reused_stream_receive_error};
use super::reducer::{ExchangeAction, WebSocketTerminalKind, reduce_websocket_event};
use super::{
    CodexWebSocketExchangeError, CodexWebSocketRateLimitUpdates,
    CodexWebSocketResponseMetadataUpdate, CodexWebSocketResponseMetadataUpdates,
    CodexWebSocketStreamingExchange, WEBSOCKET_STREAM_BUFFER, reusable_websocket_metadata,
};

pub(in crate::transport::websocket) struct WebSocketStreamPoolReturn {
    pub(in crate::transport::websocket) lease: WebSocketPoolLease,
    pub(in crate::transport::websocket) reused: bool,
    pub(in crate::transport::websocket) lifetime: super::super::pool::WebSocketConnectionLifetime,
    pub(in crate::transport::websocket) created_at: tokio::time::Instant,
    pub(in crate::transport::websocket) initial_search_declared: bool,
}

#[derive(Debug, Clone, Copy)]
enum StreamWebSocketDiscardReason {
    ClientCancelled,
    DownstreamSendFailed,
    IncompleteResponse,
    FailedResponse,
    UnexpectedBinaryEvent,
    PoolShutdown,
    UpstreamClosed,
    UpstreamReceiveFailed,
}

impl StreamWebSocketDiscardReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::ClientCancelled => "client_cancelled",
            Self::DownstreamSendFailed => "downstream_send_failed",
            Self::IncompleteResponse => "incomplete_response",
            Self::FailedResponse => "failed_response",
            Self::UnexpectedBinaryEvent => "unexpected_binary_event",
            Self::PoolShutdown => "pool_shutdown",
            Self::UpstreamClosed => "upstream_closed",
            Self::UpstreamReceiveFailed => "upstream_receive_failed",
        }
    }
}

pub(in crate::transport::websocket) async fn stream_websocket_response(
    mut websocket: PumpedWebSocket,
    mut metadata: CodexWebSocketConnectionMetadata,
    (pool_return, continuation): (
        Option<WebSocketStreamPoolReturn>,
        WebSocketContinuationState,
    ),
    generate: bool,
    stream_idle_timeout: Option<Duration>,
    trace: TraceContext,
    response_control: Option<(&ResponseControl, InFlightInterruptPolicy)>,
) -> Result<CodexWebSocketStreamingExchange, CodexWebSocketExchangeError> {
    websocket.bind_control(response_control);
    let downstream_cancellation = response_control
        .and_then(|(control, _)| control.connection_cancellation())
        .cloned();
    let websocket_connection_id = websocket.connection_id();
    let mut response_metadata = metadata.clone();
    // 握手 ETag 留给首次生成；预热时保留池中快照，生成时只保留本次交付的副本
    let omit_etag = if generate {
        &mut metadata.response_metadata
    } else {
        &mut response_metadata.response_metadata
    };
    omit_etag.models_etag = None;
    omit_etag
        .client_headers
        .retain(|(name, _)| !name.eq_ignore_ascii_case("x-models-etag"));
    let rate_limit_updates = Arc::new(Mutex::new(Vec::new()));
    let rate_limit_updates_for_task = Arc::clone(&rate_limit_updates);
    let response_metadata_updates = Arc::new(Mutex::new(CodexWebSocketResponseMetadataUpdate {
        turn_state: metadata.turn_state.clone(),
        failed_continuation: None,
    }));
    let response_metadata_updates_for_task = Arc::clone(&response_metadata_updates);
    let (tx, rx) = mpsc::channel(WEBSOCKET_STREAM_BUFFER);
    let (first_reply, size_rejection) = oneshot::channel();
    let (task_tracker, shutdown) = pool_return
        .as_ref()
        .map(|pool_return| pool_return.lease.stream_task_context())
        .map_or_else(
            || (None, CancellationToken::new()),
            |(tasks, shutdown)| (Some(tasks), shutdown),
        );
    let forward = async move {
        forward_websocket_response_stream(WebSocketStreamForwardState {
            websocket,
            metadata,
            pool_return,
            continuation,
            stream_idle_timeout,
            first_reply: Some(first_reply),
            delivery: WebSocketStreamDelivery {
                trace,
                shutdown,
                downstream_cancellation,
                tx,
            },
            rate_limit_updates: rate_limit_updates_for_task,
            response_metadata_updates: response_metadata_updates_for_task,
        })
        .await;
    };
    if let Some(task_tracker) = task_tracker {
        drop(task_tracker.spawn(forward));
    } else {
        drop(tokio::spawn(forward));
    }

    let body = futures::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });

    // 在暴露传输类型前处理上游对当前请求的明确拒绝；首个文本（含内部元数据）即确定 WS
    if let Ok(error) = size_rejection.await {
        return Err(error);
    }
    Ok(CodexWebSocketStreamingExchange {
        routing_affinity: response_metadata.routing_affinity,
        websocket_connection_id,
        body: ResponseStream::new(body),
        turn_state: response_metadata.turn_state,
        set_cookie_headers: response_metadata.set_cookie_headers,
        rate_limit_headers: response_metadata.rate_limit_headers,
        rate_limit_updates,
        response_metadata_updates,
        pool_decision: None,
        connection_local_continuation: false,
        socket_location: None,
        diagnostics: response_metadata.diagnostics,
        response_metadata: response_metadata.response_metadata,
    })
}

struct WebSocketStreamForwardState {
    websocket: PumpedWebSocket,
    metadata: CodexWebSocketConnectionMetadata,
    pool_return: Option<WebSocketStreamPoolReturn>,
    continuation: WebSocketContinuationState,
    stream_idle_timeout: Option<Duration>,
    rate_limit_updates: CodexWebSocketRateLimitUpdates,
    response_metadata_updates: CodexWebSocketResponseMetadataUpdates,
    first_reply: Option<oneshot::Sender<CodexWebSocketExchangeError>>,
    delivery: WebSocketStreamDelivery,
}

struct WebSocketStreamDelivery {
    trace: TraceContext,
    shutdown: CancellationToken,
    downstream_cancellation: Option<gateway_core::lifecycle::CancellationToken>,
    tx: mpsc::Sender<Result<ResponseChunk, CodexWebSocketExchangeError>>,
}

impl WebSocketStreamDelivery {
    async fn cancelled(&self) -> StreamWebSocketDiscardReason {
        let (reason, discard_reason) = tokio::select! {
            biased;
            () = async {
                match &self.downstream_cancellation {
                    Some(cancellation) => cancellation.cancelled().await,
                    None => std::future::pending().await,
                }
            } => ("downstream_connection_closed", StreamWebSocketDiscardReason::ClientCancelled),
            () = self.tx.closed() => ("receiver_dropped", StreamWebSocketDiscardReason::ClientCancelled),
            () = self.shutdown.cancelled() => ("pool_shutdown", StreamWebSocketDiscardReason::PoolShutdown),
        };
        self.trace
            .record("upstream.cancelled", json!({"reason": reason}));
        discard_reason
    }

    async fn send(
        &self,
        event: Result<ResponseChunk, CodexWebSocketExchangeError>,
    ) -> Result<(), StreamWebSocketDiscardReason> {
        // 终态与错误也可能被满队列阻塞，所有交付等待都必须响应取消和停机
        tokio::select! {
            biased;
            reason = self.cancelled() => Err(reason),
            result = self.tx.send(event) => result.map_err(|_| {
                self.trace.record("upstream.forward.failed", json!({"reason": "receiver_dropped"}));
                StreamWebSocketDiscardReason::DownstreamSendFailed
            }),
        }
    }
}

async fn forward_websocket_response_stream(state: WebSocketStreamForwardState) {
    let WebSocketStreamForwardState {
        mut websocket,
        mut metadata,
        mut pool_return,
        mut continuation,
        stream_idle_timeout,
        rate_limit_updates,
        response_metadata_updates,
        mut first_reply,
        delivery,
    } = state;
    let trace = &delivery.trace;
    // 受托传输也要保留上一轮响应的重试裁决，物理连接租约只由持有方保存
    let reused_connection =
        websocket.remote.is_some() || pool_return.as_ref().is_some_and(|pool| pool.reused);
    let defer_failed_continuation = continuation.latest_response_id().is_some();
    let mut last_event_type = None;
    // 官方 run_websocket_response_stream 按响应消费 metadata 事件；它们不属于握手头
    // 复用连接时恢复握手快照，避免上一轮模型信息及普通响应头随每次请求累积
    let opening_response_metadata = metadata.response_metadata.clone();
    loop {
        let message = tokio::select! {
            biased;
            reason = delivery.cancelled() => {
                discard_stream_websocket(websocket, pool_return, reason).await;
                return;
            }
            message = next_websocket_message(
                &mut websocket,
                stream_idle_timeout.filter(|timeout| !timeout.is_zero()).unwrap_or(super::super::pool::DEFAULT_STREAM_IDLE_TIMEOUT),
            ) => message,
        };
        let message = match message {
            Ok(message) => message,
            Err(error) => {
                let observation = connection_observation(&websocket, &error);
                trace.record(
                    "upstream.read.failed",
                    json!({
                        "lastEventType": last_event_type,
                        "failureReason": error.transport_failure_reason().unwrap_or_else(|| observation.exit_reason()),
                        "connectionId": observation.connection_id().to_string(),
                        "connectionAgeMs": observation.age_ms(),
                        "connectionIdleMs": observation.idle_ms(),
                        "reused": reused_connection,
                        "error": diagnostic_json(&json!({"message": error.to_string()})),
                    }),
                );
                discard_stream_websocket(
                    websocket,
                    pool_return,
                    StreamWebSocketDiscardReason::UpstreamReceiveFailed,
                )
                .await;
                let error = error.with_connection_observation(observation);
                let error = if reused_connection {
                    reused_stream_receive_error(error)
                } else {
                    error
                };
                let _ = delivery.send(Err(error)).await;
                return;
            }
        };
        let Some(message) = message else {
            break;
        };
        let raw = match message {
            tungstenite::Message::Text(text) => {
                first_reply.take();
                text
            }
            tungstenite::Message::Binary(bytes) => {
                trace.capture("upstream.binary", &bytes);
                let error = CodexWebSocketExchangeError::UnexpectedBinaryEvent;
                let observation = connection_observation(&websocket, &error);
                discard_stream_websocket(
                    websocket,
                    pool_return,
                    StreamWebSocketDiscardReason::UnexpectedBinaryEvent,
                )
                .await;
                let _ = delivery
                    .send(Err(error.with_connection_observation(observation)))
                    .await;
                return;
            }
            tungstenite::Message::Close(frame) => {
                if let Some(frame) = &frame {
                    trace.dump("upstream.close.reason", frame.reason.as_bytes());
                }
                trace.record("upstream.close", json!({
                    "code": frame.as_ref().map(|frame| u16::from(frame.code)),
                    "reason": frame.as_ref().map(|frame| diagnostic_json(&json!({"message": frame.reason.as_str()}))),
                    "lastEventType": last_event_type, "terminalSeen": false,
                    "connectionId": websocket.connection_id().to_string(),
                }));
                let websocket_connection_id = websocket.connection_id();
                let error = CodexWebSocketExchangeError::closed_before_terminal_on(
                    websocket_connection_id,
                    frame.as_ref().map(|frame| u16::from(frame.code)),
                    frame.map(|frame| frame.reason.to_string()),
                    last_event_type.clone(),
                );
                let observation = connection_observation(&websocket, &error);
                discard_stream_websocket(
                    websocket,
                    pool_return,
                    StreamWebSocketDiscardReason::UpstreamClosed,
                )
                .await;
                let error = error.with_connection_observation(observation);
                if error.message_too_big_close()
                    && let Some(first_reply) = first_reply.take()
                {
                    let _ = first_reply.send(error);
                    return;
                }
                let error = if reused_connection {
                    reused_stream_receive_error(error)
                } else {
                    error
                };
                let _ = delivery.send(Err(error)).await;
                return;
            }
            _ => continue,
        };
        let reduced = match reduce_websocket_event(&raw, trace, &mut metadata, &mut continuation) {
            Ok(reduced) => reduced,
            Err(error) => {
                let observation =
                    (!matches!(error.classified(), CodexWebSocketExchangeError::Upstream(_)))
                        .then(|| connection_observation(&websocket, &error));
                discard_stream_websocket(
                    websocket,
                    pool_return,
                    StreamWebSocketDiscardReason::UpstreamReceiveFailed,
                )
                .await;
                let error = match observation {
                    Some(observation) => error.with_connection_observation(observation),
                    None => error,
                };
                let _ = delivery.send(Err(error)).await;
                return;
            }
        };
        if let Some(event_type) = reduced.diagnostic_event_type {
            last_event_type = Some(event_type);
        }
        if let Some(turn_state) = reduced.turn_state_update {
            let mut pending = response_metadata_updates.lock().await;
            if pending.turn_state.is_none() {
                pending.turn_state = Some(turn_state);
            }
        }
        let (terminal, parsed) = match reduced.action {
            ExchangeAction::RateLimits(rate_limits) => {
                let observation = crate::transport::CodexRateLimitObservation {
                    rate_limits,
                    observed_at: std::time::SystemTime::now(),
                };
                rate_limit_updates.lock().await.push(observation);
                continue;
            }
            ExchangeAction::Forward { terminal, parsed } => (terminal, parsed),
            ExchangeAction::Ignore => continue,
        };
        let frame = ResponseChunk::websocket(raw, parsed);
        if let Some(terminal) = terminal {
            trace.record(
                "upstream.terminal",
                json!({"kind": format!("{terminal:?}")}),
            );
            match terminal {
                WebSocketTerminalKind::Completed | WebSocketTerminalKind::Interrupted => {
                    metadata.response_metadata = opening_response_metadata;
                    finish_stream_websocket(websocket, metadata, continuation, pool_return.take())
                        .await;
                }
                WebSocketTerminalKind::Incomplete => {
                    discard_stream_websocket(
                        websocket,
                        pool_return,
                        StreamWebSocketDiscardReason::IncompleteResponse,
                    )
                    .await;
                }
                WebSocketTerminalKind::Failed if defer_failed_continuation => {
                    // 交给解码该帧的 Provider 一次性裁决，期间保持独占，不能让其他请求取走连接
                    metadata.response_metadata = opening_response_metadata;
                    response_metadata_updates.lock().await.failed_continuation =
                        Some(Box::new(FailedContinuation {
                            websocket,
                            metadata,
                            continuation,
                            pool_return,
                        }));
                }
                WebSocketTerminalKind::Failed => {
                    discard_stream_websocket(
                        websocket,
                        pool_return,
                        StreamWebSocketDiscardReason::FailedResponse,
                    )
                    .await;
                }
            }
            // 终态交付前完成连接归还、释放或独占租约移交
            let _ = delivery.send(Ok(frame)).await;
            return;
        }
        if let Err(reason) = delivery.send(Ok(frame)).await {
            discard_stream_websocket(websocket, pool_return, reason).await;
            return;
        }
    }

    let websocket_connection_id = websocket.connection_id();
    let exit_reason = websocket.exit_reason();
    trace.record(
        "upstream.eof",
        json!({
            "lastEventType": last_event_type,
            "terminalSeen": false,
            "failureReason": exit_reason.as_ref().map(PumpExitReason::as_str),
        }),
    );
    let error = match exit_reason.as_ref() {
        Some(PumpExitReason::UpstreamCloseFrame { close }) => {
            CodexWebSocketExchangeError::closed_before_terminal_on(
                websocket_connection_id,
                close.as_ref().and_then(|close| close.code()),
                close
                    .as_ref()
                    .and_then(|close| close.reason().map(str::to_owned)),
                last_event_type,
            )
        }
        reason => CodexWebSocketExchangeError::StreamEndedBeforeTerminal {
            reason: reason.map_or("stream_eof", PumpExitReason::as_str),
            timeout: match reason {
                Some(
                    PumpExitReason::PingWriteTimeout { timeout }
                    | PumpExitReason::PongWriteTimeout { timeout },
                ) => Some(*timeout),
                _ => None,
            },
            last_event_type,
        },
    };
    let observation = connection_observation(&websocket, &error);
    discard_stream_websocket(
        websocket,
        pool_return,
        StreamWebSocketDiscardReason::UpstreamClosed,
    )
    .await;
    let error = error.with_connection_observation(observation);
    let error = if reused_connection {
        reused_stream_receive_error(error)
    } else {
        error
    };
    let _ = delivery.send(Err(error)).await;
}

/// 未消费即取消时，连接和池租约各自通过 Drop 回收
pub(crate) struct FailedContinuation {
    websocket: PumpedWebSocket,
    metadata: CodexWebSocketConnectionMetadata,
    continuation: WebSocketContinuationState,
    pool_return: Option<WebSocketStreamPoolReturn>,
}

impl std::fmt::Debug for FailedContinuation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FailedContinuation").finish_non_exhaustive()
    }
}

impl FailedContinuation {
    pub(crate) async fn resolve(self, retry: bool) -> bool {
        let Self {
            websocket,
            metadata,
            continuation,
            pool_return,
        } = self;
        if retry && !websocket.is_closed() && websocket.remote.is_some() {
            let retain = tungstenite::Message::Binary(bytes::Bytes::from_static(
                super::super::relay::RETAIN,
            ));
            if websocket.send(retain).await.is_err() {
                return false;
            }
            websocket.retain_control();
            true
        } else if retry && !websocket.is_closed() && pool_return.is_some() {
            let mut websocket = websocket;
            websocket.next_location = None;
            finish_stream_websocket(websocket, metadata, continuation, pool_return).await;
            true
        } else {
            discard_stream_websocket(
                websocket,
                pool_return,
                StreamWebSocketDiscardReason::FailedResponse,
            )
            .await;
            false
        }
    }
}

async fn finish_stream_websocket(
    websocket: PumpedWebSocket,
    metadata: CodexWebSocketConnectionMetadata,
    continuation: WebSocketContinuationState,
    pool_return: Option<WebSocketStreamPoolReturn>,
) {
    let Some(pool_return) = pool_return else {
        if websocket.remote.is_some() {
            websocket.retain_control();
            return;
        }
        websocket.close_and_wait().await;
        return;
    };
    pool_return
        .lease
        .put(PooledWebSocketConnection {
            websocket,
            metadata: reusable_websocket_metadata(metadata),
            continuation,
            created_at: pool_return.created_at,
            lifetime: pool_return.lifetime,
            initial_search_declared: Some(pool_return.initial_search_declared),
        })
        .await;
}

async fn discard_stream_websocket(
    websocket: PumpedWebSocket,
    pool_return: Option<WebSocketStreamPoolReturn>,
    reason: StreamWebSocketDiscardReason,
) {
    let websocket_connection_id = websocket.connection_id();
    let observation = websocket.observation();
    let tombstone_observation = if observation.exit_reason() == "running" {
        observation.clone().with_exit_reason(reason.as_str())
    } else {
        observation.clone()
    };
    let pump_exit = websocket.exit_reason();
    let pump_exit_reason = pump_exit
        .as_ref()
        .map(PumpExitReason::as_str)
        .unwrap_or("running");
    let pump_exit_detail = pump_exit
        .as_ref()
        .and_then(PumpExitReason::detail)
        .unwrap_or_default();
    tracing::info!(
        websocket_connection_id = %websocket_connection_id,
        reason = reason.as_str(),
        pump_exit_reason,
        pump_exit_detail,
        connection_exit_reason = observation.exit_reason(),
        connection_age_ms = observation.age_ms(),
        connection_idle_ms = observation.idle_ms(),
        pooled = pool_return.is_some(),
        "Discarding Responses WebSocket stream"
    );
    if let Some(pool_return) = pool_return {
        pool_return
            .lease
            .discard_with_observation(tombstone_observation)
            .await;
    }
    websocket.abort_and_wait().await;
}

fn connection_observation(
    websocket: &PumpedWebSocket,
    error: &CodexWebSocketExchangeError,
) -> WebSocketConnectionObservation {
    let observation = websocket.observation();
    if observation.exit_reason() != "running" {
        return observation;
    }
    observation.with_exit_reason(exchange_exit_reason(error))
}

fn exchange_exit_reason(error: &CodexWebSocketExchangeError) -> &'static str {
    match error.classified() {
        CodexWebSocketExchangeError::Transport(error) => transport_metric_reason(error),
        CodexWebSocketExchangeError::ClosedBeforeTerminal(close) => {
            if close.code() == Some(1000) {
                "normal_close"
            } else {
                "upstream_close"
            }
        }
        CodexWebSocketExchangeError::StreamEndedBeforeTerminal { reason, .. } => reason,
        CodexWebSocketExchangeError::ReceiveIdleTimeout { .. } => "receive_idle_timeout",
        CodexWebSocketExchangeError::UnexpectedBinaryEvent => "unexpected_binary_event",
        _ => "exchange_failure",
    }
}
