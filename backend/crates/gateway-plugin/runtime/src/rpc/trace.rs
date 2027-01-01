//! 记录请求内的 RPC 首结果、宿主回调等待区间与流消费终态，不采集调用参数或返回内容

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use gateway_core::diagnostics::TraceContext;
use gateway_plugin_sdk::{ErrorCode, Handshake, Stage};
use serde_json::json;

use super::RpcError;

#[derive(Default)]
struct Interval {
    active: usize,
    since: Option<Instant>,
    total: Duration,
}

impl Interval {
    fn enter(&mut self, now: Instant) {
        self.active += 1;
        self.since.get_or_insert(now);
    }

    fn leave(&mut self, now: Instant) {
        self.active -= 1;
        if self.active == 0
            && let Some(since) = self.since.take()
        {
            self.total += now.saturating_duration_since(since);
        }
    }

    fn elapsed(&self, now: Instant) -> Duration {
        self.total
            + self
                .since
                .map_or(Duration::ZERO, |since| now.saturating_duration_since(since))
    }
}

#[derive(Default)]
struct Totals {
    count: u64,
    callbacks: Interval,
    next: Interval,
}

/// 回调可并发，也会被父调用取消，只累计至少一个回调仍在执行的区间
#[derive(Clone, Default)]
pub(super) struct CallbackMeter(Arc<Mutex<Totals>>);

impl CallbackMeter {
    fn update<T>(&self, f: impl FnOnce(&mut Totals, Instant) -> T) -> T {
        let mut state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        f(&mut state, Instant::now())
    }

    pub(super) fn enter(self, method: &str) -> CallbackGuard {
        let next = method == gateway_plugin_sdk::call::middleware::NEXT_METHOD;
        self.update(|state, now| {
            state.count += 1;
            state.callbacks.enter(now);
            if next {
                state.next.enter(now);
            }
        });
        CallbackGuard { meter: self, next }
    }
}

pub(super) struct CallbackGuard {
    meter: CallbackMeter,
    next: bool,
}

impl Drop for CallbackGuard {
    fn drop(&mut self) {
        self.meter.update(|state, now| {
            state.callbacks.leave(now);
            if self.next {
                state.next.leave(now);
            }
        });
    }
}

fn outcome(error: &RpcError) -> &'static str {
    match error {
        RpcError::Remote(fault) if fault.code == ErrorCode::Timeout => "timeout",
        RpcError::Remote(fault) if fault.code == ErrorCode::Cancelled => "cancelled",
        _ => error.diagnostic().0,
    }
}

/// 诊断标识只在宿主内使用，不复用 RPC 编号或资源句柄
pub(crate) struct Span {
    trace: TraceContext,
    id: uuid::Uuid,
}

impl Span {
    pub(crate) fn decision(&self, mut data: serde_json::Value) {
        data["spanId"] = self.id.to_string().into();
        self.trace.record("plugin.decision", data);
    }
}

pub(super) struct CallTrace<'a> {
    span: Option<Span>,
    handshake: &'a Handshake,
    version: &'a str,
    stage: Stage,
    started: Instant,
    queued: Option<Duration>,
    request_bytes: usize,
    pub(super) meter: CallbackMeter,
}

impl<'a> CallTrace<'a> {
    pub(super) fn start(
        trace: TraceContext,
        handshake: &'a Handshake,
        version: &'a str,
        stage: Stage,
    ) -> Option<Self> {
        trace.is_enabled().then(|| Self {
            span: Some(Span {
                trace,
                id: uuid::Uuid::new_v4(),
            }),
            handshake,
            version,
            stage,
            started: Instant::now(),
            queued: None,
            request_bytes: 0,
            meter: CallbackMeter::default(),
        })
    }

    pub(super) fn admitted(&mut self, wait: Duration) {
        self.queued = Some(wait);
    }

    pub(super) fn submitted(&mut self, bytes: usize) {
        self.request_bytes = bytes;
    }

    pub(super) fn finish(
        &mut self,
        result: Result<usize, &RpcError>,
        streaming: bool,
    ) -> Option<Span> {
        let span = self.span.take()?;
        let (count, callbacks, next, duration) = self.meter.update(|state, now| {
            (
                state.count,
                state.callbacks.elapsed(now),
                state.next.elapsed(now),
                now.duration_since(self.started),
            )
        });
        let status = result.map_or_else(outcome, |_| if streaming { "streaming" } else { "ok" });
        span.trace.record(
            "plugin.call",
            json!({
                "spanId": span.id.to_string(),
                "pluginId": self.handshake.plugin_id,
                "instanceId": self.handshake.instance_id,
                "version": self.version,
                "generation": self.handshake.generation,
                "stage": self.stage,
                "outcome": status,
                "durationUs": duration.as_micros() as u64,
                "queueUs": self.queued.unwrap_or(duration).as_micros() as u64,
                "callbacks": count,
                "callbackUs": callbacks.as_micros() as u64,
                "nextUs": next.as_micros() as u64,
                "requestBytes": self.request_bytes,
                "responseBytes": result.unwrap_or_default(),
            }),
        );
        Some(span)
    }
}

impl Drop for CallTrace<'_> {
    fn drop(&mut self) {
        if self.span.is_some() {
            self.finish(Err(&RpcError::Cancelled), false);
        }
    }
}

/// 消费者持有，单次 next 被取消不会结束整条流
pub(in crate::rpc) struct StreamTrace {
    span: Span,
    started: Instant,
    bytes: u64,
}

impl StreamTrace {
    pub(in crate::rpc) fn new(span: Span) -> Self {
        Self {
            span,
            started: Instant::now(),
            bytes: 0,
        }
    }

    pub(in crate::rpc) fn span(&self) -> &Span {
        &self.span
    }

    pub(in crate::rpc) fn delivered(&mut self, bytes: usize) {
        self.bytes = self.bytes.saturating_add(bytes as u64);
    }

    pub(in crate::rpc) fn finish(self, error: Option<&RpcError>) {
        self.span.trace.record(
            "plugin.stream",
            json!({
                "spanId": self.span.id.to_string(),
                "durationUs": self.started.elapsed().as_micros() as u64,
                "responseBytes": self.bytes,
                "outcome": error.map_or("ok", outcome),
            }),
        );
    }
}
