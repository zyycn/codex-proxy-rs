//! 首部与最近事件同时保留，流式 delta 合并，所有淘汰均有计数

use std::{
    borrow::Cow,
    collections::{BTreeMap, VecDeque},
    future::poll_fn,
    sync::{Arc, Mutex},
    task::Poll,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::Serialize;
use serde_json::{Value, json};

use crate::error::ProviderError;

use super::capture::{bounded, diagnostic_event_json, diagnostic_event_type, known_event_type};
use super::{JsonFingerprint, body_fingerprint, diagnostic_headers};

/// 完整诊断快照的编码上限，生产者与持久化适配器共用
pub const MAX_TRACE_SNAPSHOT_BYTES: usize = 128 * 1024;

const MAX_EVENTS: usize = 128;
const MAX_JSON_INSPECTION_BYTES: usize = 128 * 1024;
const REQUEST_HASH_CHUNK_BYTES: usize = 1024 * 1024;
const HEAD_EVENTS: usize = 8;
const MAX_DATA_BYTES: usize = 4096;
const MAX_BUFFER_BYTES: usize = MAX_TRACE_SNAPSHOT_BYTES / 2;
const MAX_EVIDENCE_EVENTS: usize = 64;
const MAX_EVIDENCE_DATA_BYTES: usize = 16 * 1024;
const MAX_EVIDENCE_BUFFER_BYTES: usize = MAX_TRACE_SNAPSHOT_BYTES / 2;

/// 显式传给异步任务的关联上下文；默认值禁用捕获，避免全局请求映射
#[derive(Clone, Default)]
pub struct TraceContext {
    state: Option<Arc<Mutex<TraceState>>>,
    attempt_index: u32,
    exchange_id: Option<u64>,
}

impl std::fmt::Debug for TraceContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TraceContext")
            .field("attempt_index", &self.attempt_index)
            .field("exchange_id", &self.exchange_id)
            .finish_non_exhaustive()
    }
}

struct TraceState {
    request_id: String,
    turn_hash: Option<String>,
    started_at_ms: u128,
    started: Instant,
    sequence: u64,
    exchanges: u64,
    wire_frames: u64,
    wire_bytes: u64,
    dropped_events: u64,
    dropped_evidence_events: u64,
    bytes: usize,
    evidence_bytes: usize,
    evidence_events: usize,
    stage_counts: BTreeMap<&'static str, u64>,
    stage_count_overflow: u64,
    events: VecDeque<TraceEvent>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TraceEvent {
    sequence: u64,
    last_sequence: u64,
    elapsed_ms: u64,
    last_elapsed_ms: u64,
    attempt_index: u32,
    exchange_id: Option<u64>,
    stage: &'static str,
    count: u64,
    data: Value,
    #[serde(skip)]
    bytes: usize,
    #[serde(skip)]
    evidence: bool,
}

impl TraceContext {
    /// 是否已启用请求诊断，供调用方避免构造不会保存的事实
    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        self.state.is_some()
    }

    /// 一个模型请求只创建一次，所有 attempt 共享同一有界时间线
    #[must_use]
    pub fn new(request_id: &str) -> Self {
        Self::for_turn(request_id, None)
    }

    // 轮次摘要与时间线共用大小预算，恢复关联不依赖某一条事件的位置或保留顺序
    pub(crate) fn for_turn(request_id: &str, turn_hash: Option<String>) -> Self {
        Self {
            state: Some(Arc::new(Mutex::new(TraceState {
                request_id: bounded(request_id, 128),
                turn_hash,
                started_at_ms: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis(),
                started: Instant::now(),
                sequence: 0,
                exchanges: 0,
                wire_frames: 0,
                wire_bytes: 0,
                dropped_events: 0,
                dropped_evidence_events: 0,
                bytes: 0,
                evidence_bytes: 0,
                evidence_events: 0,
                stage_counts: BTreeMap::new(),
                stage_count_overflow: 0,
                events: VecDeque::new(),
            }))),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn attempt(&self, attempt_index: u32) -> Self {
        Self {
            state: self.state.clone(),
            attempt_index,
            exchange_id: None,
        }
    }

    /// 一个 attempt 中的每次实际 transport exchange 也有独立编号
    #[must_use]
    pub fn exchange(&self, transport: &'static str) -> Self {
        let mut context = self.clone();
        if let Some(state) = &self.state {
            let mut state = state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.exchanges += 1;
            context.exchange_id = Some(state.exchanges);
        }
        context.record("upstream.exchange.started", json!({"transport": transport}));
        context
    }

    /// details 只允许调用方构造的诊断事实；不接收原始请求/响应正文
    pub fn record(&self, stage: &'static str, data: Value) {
        self.push(stage, data, false);
    }

    /// 仅接收 owner 提取的有界安全事实，预留预算避免被常规流事件挤掉
    pub fn record_evidence(&self, stage: &'static str, data: Value) {
        self.push_with_retention(stage, data, false, true, MAX_EVIDENCE_DATA_BYTES);
    }

    /// 诊断正文与导出分类来自同一失败，导出路径不接收任意 JSON 或上游文案
    pub fn record_provider_failure(&self, error: &ProviderError) {
        if !self.is_enabled() {
            return;
        }
        let data = json!({
            "kind": error.kind().as_str(), "sendState": error.send_state().as_str(),
            "recovery": {
                "replaySafe": error.replay_is_safe(),
                "retryProhibited": error.retry_is_prohibited(),
                "sameAccountRetryBlocked": error.same_account_retry_blocked(),
                "sameAccountCredentialRetry": error.retries_same_account(),
                "intent": error.pre_delivery_retry().map(|intent| format!("{intent:?}")),
                "continuationFailure": error.continuation_failure().map(|failure| format!("{failure:?}")),
                "continuationDisposition": error.continuation_recovery_disposition().map(|disposition| format!("{disposition:?}")),
                "retryAfterMs": error.retry_after().map(|delay| delay.as_millis()),
            },
            "diagnostic": error.diagnostic().map(|diagnostic| json!({
                "stage": diagnostic.stage(), "code": diagnostic.code(), "message": diagnostic.as_str(),
            })),
            "upstreamStatus": error.upstream_status(),
            "upstreamRequestId": error.upstream_request_id().map(|id| id.as_str()),
        });
        self.push("attempt.failed", data, false);
    }

    /// 同一个头部边界只采集一次：默认脱敏，显式开启 dump 时另存完整字节
    /// facts 必须为调用方构造的安全对象；仅受控诊断头可明文保留，完整头部另存 dump
    pub fn headers<'a>(
        &self,
        stage: &'static str,
        mut facts: Value,
        headers: impl IntoIterator<Item = (&'a str, &'a [u8])>,
    ) {
        if self.state.is_none() {
            return;
        }
        let Some(facts_object) = facts.as_object_mut() else {
            return;
        };
        let headers: Vec<_> = headers.into_iter().collect();
        let summary = diagnostic_headers(
            headers
                .iter()
                .map(|(name, value)| (*name, std::str::from_utf8(value).unwrap_or("<binary>"))),
        );
        facts_object.insert("headers".to_owned(), summary);
        self.record(stage, facts);
        if tracing::enabled!(target: "request_dump", tracing::Level::INFO) {
            let values: Vec<_> = headers
                .iter()
                .map(|(name, value)| json!({"name": name, "valueBase64": STANDARD.encode(value)}))
                .collect();
            if let Ok(bytes) = serde_json::to_vec(&json!({"headers": values})) {
                self.dump(stage, &bytes);
            }
        }
    }

    /// 入站 JSON 先记录再解析业务语义，包括未知事件和 metadata
    /// 原文仅在现有 request_dump 开关打开时写入其独立文件
    pub fn capture(&self, stage: &'static str, bytes: &[u8]) {
        self.dump(stage, bytes);
        self.capture_named_event(stage, bytes, None);
    }

    /// 大请求只借用原始字节，每次轮询处理一段，全部完成后再发布摘要
    pub async fn capture_request(&self, stage: &'static str, mut bytes: &[u8]) {
        if !self.is_enabled() {
            return;
        }
        if bytes.len() <= MAX_JSON_INSPECTION_BYTES {
            self.capture(stage, bytes);
            return;
        }
        self.dump(stage, bytes);
        let mut digest = JsonFingerprint::default();
        poll_fn(|cx| {
            let (chunk, rest) = bytes.split_at(bytes.len().min(REQUEST_HASH_CHUNK_BYTES));
            digest.update(chunk);
            bytes = rest;
            if bytes.is_empty() {
                Poll::Ready(())
            } else {
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        })
        .await;
        self.record_size_gap(stage, digest.finish());
    }

    /// 已转储原始数据时，只提取完整事件的安全摘要
    pub fn capture_named_event(&self, stage: &'static str, bytes: &[u8], name: Option<&str>) {
        if !self.inspect_body(stage, bytes) {
            return;
        }
        if may_contain_delta_event(bytes, name) {
            match probe_json_event_type(bytes) {
                Ok(probed) => {
                    let event_type = probed.as_deref().or(name);
                    if let Some(event_type) = event_type.filter(|kind| kind.ends_with(".delta")) {
                        let (merged, kind) = self.merge_delta_by_name(stage, event_type);
                        if !merged {
                            let kind = kind.unwrap_or_else(|| diagnostic_event_type(event_type));
                            self.push(
                                stage,
                                json!({
                                    "body": body_fingerprint(bytes),
                                    "eventType": kind,
                                    "jsonValid": true,
                                    "metadata": null,
                                }),
                                true,
                            );
                        }
                        return;
                    }
                }
                Err(_) => {
                    self.record_event(stage, bytes, None, name);
                    return;
                }
            }
        }
        let parsed = serde_json::from_slice::<Value>(bytes).ok();
        self.record_event(stage, bytes, parsed.as_ref(), name);
    }

    /// 复用传输层对同一帧的解析结果，解析失败时仍按原始字节记录
    pub fn capture_parsed(&self, stage: &'static str, bytes: &[u8], parsed: Option<&Value>) {
        self.dump(stage, bytes);
        if self.inspect_body(stage, bytes) {
            self.record_event(stage, bytes, parsed, None);
        }
    }

    fn inspect_body(&self, stage: &'static str, bytes: &[u8]) -> bool {
        if !self.is_enabled() {
            return false;
        }
        if bytes.len() > MAX_JSON_INSPECTION_BYTES {
            self.record_size_gap(stage, body_fingerprint(bytes));
            return false;
        }
        true
    }

    fn record_size_gap(&self, stage: &'static str, body: Value) {
        self.record(
            "capture.gap",
            json!({"reason": "json_inspection_size_limit", "stage": stage, "body": body}),
        );
    }

    fn record_event(
        &self,
        stage: &'static str,
        bytes: &[u8],
        parsed: Option<&Value>,
        name: Option<&str>,
    ) {
        let event_type = parsed
            .and_then(|v| v.get("type"))
            .and_then(Value::as_str)
            .or(name);
        // 后缀只用于观测合并，不授予明文权限，未知事件用摘要区分
        let delta = event_type.is_some_and(|kind| kind.ends_with(".delta"));
        let mut precomputed_kind = None;
        if let Some(event_type) = event_type.filter(|_| delta) {
            let (merged, kind) = self.merge_delta_by_name(stage, event_type);
            if merged {
                return;
            }
            precomputed_kind = kind;
        }
        let kind = precomputed_kind.or_else(|| event_type.map(diagnostic_event_type));
        let data = json!({
            "body": body_fingerprint(bytes),
            "eventType": kind,
            "jsonValid": parsed.is_some(),
            "metadata": parsed.filter(|_| !delta)
                .map(|value| diagnostic_event_json(value, stage)),
        });
        self.push(stage, data, delta);
    }

    /// 只记录业务解析边界，metadata 已由 transport 在解析前捕获
    pub fn wire_event(&self, protocol: &str, event_type: Option<&str>) {
        if !self.is_enabled() {
            return;
        }
        let delta = event_type.is_some_and(|kind| kind.ends_with(".delta"));
        let mut precomputed_kind = None;
        if let Some(event_type) = event_type.filter(|_| delta) {
            let (merged, kind) = self.merge_delta_by_name("provider.event", event_type);
            if merged {
                return;
            }
            precomputed_kind = kind;
        }
        let kind = precomputed_kind.or_else(|| event_type.map(diagnostic_event_type));
        self.push(
            "provider.event",
            json!({"protocol": protocol, "eventType": kind}),
            delta,
        );
    }

    // 合并只保留首帧证据，已知事件类型直接按字符串比较，避免每次合并都分配 Value
    fn merge_delta_by_name(&self, stage: &'static str, event_type: &str) -> (bool, Option<Value>) {
        let Some(state) = self.state.as_ref() else {
            return (false, None);
        };
        let kind = (!known_event_type(event_type)).then(|| body_fingerprint(event_type.as_bytes()));
        let mut state = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let merged = match &kind {
            None => state.merge_delta_str(self, stage, event_type),
            Some(summary) => state.merge_delta(self, stage, Some(summary)),
        };
        (merged, kind)
    }

    /// 完整报文捕获与摘要使用相同 request / attempt / exchange ID
    pub fn dump(&self, stage: &'static str, bytes: &[u8]) {
        if !tracing::enabled!(target: "request_dump", tracing::Level::INFO) {
            return;
        }
        if let Some(state) = &self.state {
            let mut state = state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.wire_frames += 1;
            state.wire_bytes = state.wire_bytes.saturating_add(bytes.len() as u64);
            let wire_sequence = state.wire_frames;
            let chunk_count = bytes.len().div_ceil(32 * 1024).max(1);
            // 图像或大型 WebSocket 帧也必须遵守单条日志的大小上限
            for chunk_index in 0..chunk_count {
                let start = chunk_index * 32 * 1024;
                let chunk = &bytes[start..bytes.len().min(start + 32 * 1024)];
                tracing::info!(target: "request_dump", request_id = %state.request_id,
                    attempt_index = self.attempt_index, exchange_id = self.exchange_id,
                    stage, wire_sequence, chunk_index, chunk_count,
                    body_bytes = bytes.len(), body_base64 = %STANDARD.encode(chunk),
                    contains_sensitive_data = true, "diagnostic wire capture");
            }
        }
    }

    /// 与请求终态原子持久化；旧记录没有此字段，不伪造历史时间线
    #[must_use]
    pub fn snapshot(&self) -> Option<Value> {
        let mut state = self
            .state
            .as_ref()?
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            let snapshot = state.snapshot();
            if snapshot.to_string().len() <= MAX_TRACE_SNAPSHOT_BYTES {
                return Some(snapshot);
            }
            // 完整编码还包含计数与外层字段，超限时先淘汰普通事件并保留丢弃计数
            // 元数据本身无法容纳时省略诊断，不能让辅助观测阻断请求终态写入
            let index =
                regular_eviction_index(&state).or_else(|| evidence_eviction_index(&state))?;
            remove_event(&mut state, index);
        }
    }

    fn push(&self, stage: &'static str, data: Value, coalesce: bool) {
        self.push_with_retention(
            stage,
            data,
            coalesce,
            important_stage(stage),
            MAX_DATA_BYTES,
        );
    }

    fn push_with_retention(
        &self,
        stage: &'static str,
        mut data: Value,
        coalesce: bool,
        evidence: bool,
        data_limit: usize,
    ) {
        let Some(state) = &self.state else { return };
        let mut encoded = serde_json::to_vec(&data).unwrap_or_default();
        if encoded.len() > data_limit {
            let mut summary = json!({"truncated": true, "summary": body_fingerprint(&encoded)});
            if stage == "attempt.failed" {
                // 过长诊断的指纹不能挤掉已经由 Provider 分类的失败原因
                // 保持有界，完整诊断仍由终态错误记录保存
                for key in ["kind", "sendState"] {
                    if let Some(value) = data.get(key).and_then(Value::as_str) {
                        summary[key] = json!(bounded(value, 64));
                    }
                }
                summary["upstreamStatus"] =
                    json!(data.get("upstreamStatus").and_then(Value::as_u64));
                if let Some(recovery) = data.get("recovery") {
                    let mut kept = json!({});
                    for key in [
                        "replaySafe",
                        "retryProhibited",
                        "sameAccountRetryBlocked",
                        "sameAccountCredentialRetry",
                    ] {
                        kept[key] = json!(recovery.get(key).and_then(Value::as_bool));
                    }
                    for key in ["intent", "continuationFailure", "continuationDisposition"] {
                        kept[key] = json!(
                            recovery
                                .get(key)
                                .and_then(Value::as_str)
                                .map(|value| bounded(value, 256))
                        );
                    }
                    kept["retryAfterMs"] =
                        json!(recovery.get("retryAfterMs").and_then(Value::as_u64));
                    summary["recovery"] = kept;
                }
                if let Some(diagnostic) = data.get("diagnostic").and_then(Value::as_object) {
                    let mut kept = json!({});
                    for (key, limit) in [("stage", 96), ("code", 96), ("message", 256)] {
                        if let Some(value) = diagnostic.get(key).and_then(Value::as_str) {
                            kept[key] = json!(bounded(value, limit));
                            if value.chars().count() > limit {
                                kept["truncated"] = json!(true);
                            }
                        }
                    }
                    summary["diagnostic"] = kept;
                }
            } else {
                for key in ["eventType", "body", "jsonValid"] {
                    summary[key] = data[key].clone();
                }
            }
            data = summary;
            encoded = serde_json::to_vec(&data).unwrap_or_default();
        }
        let mut state = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // 准备首帧期间其他任务仍可能写入同一时间线
        if coalesce && state.merge_delta(self, stage, data.get("eventType")) {
            return;
        }
        let (sequence, elapsed_ms) = state.advance(stage);
        // 普通日志只输出有界安全事实；进程意外退出时仍可按 ID 检索已发生阶段
        tracing::info!(target: "request_trace", request_id = %state.request_id,
            attempt_index = self.attempt_index, exchange_id = self.exchange_id,
            sequence, elapsed_ms, stage, data = %data, "request trace");
        let bytes = encoded.len() + 256;
        state.bytes += bytes;
        if evidence {
            state.evidence_bytes += bytes;
            state.evidence_events += 1;
        }
        state.events.push_back(TraceEvent {
            sequence,
            last_sequence: sequence,
            elapsed_ms,
            last_elapsed_ms: elapsed_ms,
            attempt_index: self.attempt_index,
            exchange_id: self.exchange_id,
            stage,
            count: 1,
            data,
            bytes,
            evidence,
        });
        while state.events.len() > MAX_EVENTS
            || state.bytes.saturating_sub(state.evidence_bytes) > MAX_BUFFER_BYTES
            || state.evidence_bytes > MAX_EVIDENCE_BUFFER_BYTES
            || state.evidence_events > MAX_EVIDENCE_EVENTS
        {
            if state.evidence_bytes > MAX_EVIDENCE_BUFFER_BYTES
                || state.evidence_events > MAX_EVIDENCE_EVENTS
            {
                if let Some(index) = evidence_eviction_index(&state) {
                    remove_event(&mut state, index);
                }
                continue;
            }
            // 相比流中间的常规事件，优先保留失败与重试决策
            // 关键事实使用独立预算，只有自身超限才会淘汰
            if let Some(index) = regular_eviction_index(&state) {
                remove_event(&mut state, index);
            } else {
                break;
            }
        }
    }
}

impl TraceState {
    fn advance(&mut self, stage: &'static str) -> (u64, u64) {
        self.sequence += 1;
        if self.stage_counts.contains_key(stage) || self.stage_counts.len() < 64 {
            *self.stage_counts.entry(stage).or_default() += 1;
        } else {
            self.stage_count_overflow += 1;
        }
        let elapsed_ms = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        (self.sequence, elapsed_ms)
    }

    fn merge_delta(
        &mut self,
        context: &TraceContext,
        stage: &'static str,
        kind: Option<&Value>,
    ) -> bool {
        self.merge_delta_where(context, stage, |current| current == kind)
    }

    fn merge_delta_str(
        &mut self,
        context: &TraceContext,
        stage: &'static str,
        event_type: &str,
    ) -> bool {
        self.merge_delta_where(context, stage, |current| {
            current.and_then(Value::as_str) == Some(event_type)
        })
    }

    fn merge_delta_where(
        &mut self,
        context: &TraceContext,
        stage: &'static str,
        matches_kind: impl FnOnce(Option<&Value>) -> bool,
    ) -> bool {
        let Some(index) = self.events.iter().rposition(|event| {
            !event.evidence
                && event.stage == stage
                && event.attempt_index == context.attempt_index
                && event.exchange_id == context.exchange_id
        }) else {
            return false;
        };
        if !matches_kind(self.events[index].data.get("eventType")) {
            return false;
        }
        let (sequence, elapsed_ms) = self.advance(stage);
        let last = &mut self.events[index];
        last.count += 1;
        last.last_sequence = sequence;
        last.last_elapsed_ms = elapsed_ms;
        true
    }

    fn snapshot(&self) -> Value {
        json!({
            "schemaVersion": 3, "requestId": self.request_id, "turnHash": self.turn_hash,
            "startedAtUnixMs": self.started_at_ms, "totalEvents": self.sequence,
            "droppedEvents": self.dropped_events, "maxEvents": MAX_EVENTS,
            "captureMode": "sanitized", "events": self.events,
            "wireDumpEnabled": tracing::enabled!(target: "request_dump", tracing::Level::INFO),
            "wireFrames": self.wire_frames, "wireBytes": self.wire_bytes,
            "maxBufferBytes": MAX_BUFFER_BYTES + MAX_EVIDENCE_BUFFER_BYTES, "headEvents": HEAD_EVENTS,
            "maxEvidenceEvents": MAX_EVIDENCE_EVENTS,
            "maxEvidenceDataBytes": MAX_EVIDENCE_DATA_BYTES,
            "maxEvidenceBufferBytes": MAX_EVIDENCE_BUFFER_BYTES,
            "droppedEvidenceEvents": self.dropped_evidence_events,
            "stageCounts": self.stage_counts,
            "stageCountOverflow": self.stage_count_overflow,
            "snapshotBoundary": "execution_finalization",
        })
    }
}

fn regular_eviction_index(state: &TraceState) -> Option<usize> {
    (HEAD_EVENTS..state.events.len().saturating_sub(8))
        .find(|index| !state.events[*index].evidence)
        .or_else(|| {
            (HEAD_EVENTS..state.events.len())
                .chain(0..HEAD_EVENTS.min(state.events.len()))
                .find(|index| !state.events[*index].evidence)
        })
}

fn evidence_eviction_index(state: &TraceState) -> Option<usize> {
    state
        .events
        .iter()
        .position(|event| event.evidence && event.stage != "request.routed")
        .or_else(|| state.events.iter().position(|event| event.evidence))
}

fn remove_event(state: &mut TraceState, index: usize) {
    if let Some(event) = state.events.remove(index) {
        state.bytes = state.bytes.saturating_sub(event.bytes);
        state.dropped_events += event.count;
        if event.evidence {
            state.evidence_bytes = state.evidence_bytes.saturating_sub(event.bytes);
            state.evidence_events = state.evidence_events.saturating_sub(1);
            state.dropped_evidence_events += event.count;
        }
    }
}

fn important_stage(stage: &str) -> bool {
    matches!(
        stage,
        "request.routed"
            | "attempt.started"
            | "account.selection"
            | "account.selected"
            | "attempt.failed"
            | "retry.decided"
            | "retry.policy"
            | "request.finished"
            | "upstream.exchange.started"
            | "upstream.response.headers"
            | "upstream.close"
            | "upstream.read.failed"
            | "upstream.payload.sent"
            | "capture.gap"
    )
}

impl Drop for TraceState {
    fn drop(&mut self) {
        tracing::info!(target: "request_trace", request_id = %self.request_id,
            stage = "request.trace.closed", total_events = self.sequence,
            dropped_events = self.dropped_events, wire_frames = self.wire_frames,
            wire_bytes = self.wire_bytes, "request diagnostic capture closed");
    }
}

fn may_contain_delta_event(bytes: &[u8], name: Option<&str>) -> bool {
    // IgnoredAny 不提供完整 Value 的深度与字符串校验
    // 快路径只处理普通 ASCII 扁平对象，其他形状由原解析器决定诊断事实
    let object = bytes.trim_ascii_start();
    if object.first() != Some(&b'{')
        || object[1..]
            .iter()
            .any(|b| !b.is_ascii() || matches!(b, b'{' | b'[' | b'\\' | b'$'))
    {
        return false;
    }
    if name.is_some_and(|kind| kind.ends_with(".delta")) {
        return true;
    }
    let mut rest = bytes;
    while let Some(dot) = rest.iter().position(|byte| *byte == b'.') {
        rest = &rest[dot + 1..];
        if rest.starts_with(b"delta") {
            return true;
        }
    }
    false
}

// 校验完整 JSON 语法并仅提取顶层字符串 type，避免为可合并的 delta 帧构造整棵 Value 树
fn probe_json_event_type(bytes: &[u8]) -> Result<Option<Cow<'_, str>>, serde_json::Error> {
    use serde::de::{Deserialize, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};

    macro_rules! accept_non_string_primitives {
        ($wrap:ident) => {
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok($wrap(None))
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok($wrap(None))
            }
            fn visit_i128<E>(self, _: i128) -> Result<Self::Value, E> {
                Ok($wrap(None))
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok($wrap(None))
            }
            fn visit_u128<E>(self, _: u128) -> Result<Self::Value, E> {
                Ok($wrap(None))
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok($wrap(None))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok($wrap(None))
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok($wrap(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok($wrap(None))
            }
        };
    }

    struct MapKeyIsType(bool);

    impl<'de> Deserialize<'de> for MapKeyIsType {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct KeyVisitor;

            impl<'de> Visitor<'de> for KeyVisitor {
                type Value = MapKeyIsType;

                fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    formatter.write_str("a JSON object key")
                }

                fn visit_borrowed_str<E>(self, value: &'de str) -> Result<Self::Value, E> {
                    Ok(MapKeyIsType(value == "type"))
                }

                fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
                    Ok(MapKeyIsType(value == "type"))
                }
            }

            deserializer.deserialize_str(KeyVisitor)
        }
    }

    struct OptionalString<'a>(Option<Cow<'a, str>>);

    impl<'de> Deserialize<'de> for OptionalString<'de> {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct StringOrIgnored;

            impl<'de> Visitor<'de> for StringOrIgnored {
                type Value = OptionalString<'de>;

                fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    formatter.write_str("any valid JSON value")
                }

                accept_non_string_primitives!(OptionalString);

                fn visit_borrowed_str<E>(self, value: &'de str) -> Result<Self::Value, E> {
                    Ok(OptionalString(Some(Cow::Borrowed(value))))
                }

                fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
                    Ok(OptionalString(Some(Cow::Owned(value.to_owned()))))
                }

                fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
                    Ok(OptionalString(Some(Cow::Owned(value))))
                }

                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                    while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                    Ok(OptionalString(None))
                }
            }

            deserializer.deserialize_any(StringOrIgnored)
        }
    }

    struct EventProbe<'a>(Option<Cow<'a, str>>);

    impl<'de> Deserialize<'de> for EventProbe<'de> {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct ProbeVisitor;

            impl<'de> Visitor<'de> for ProbeVisitor {
                type Value = EventProbe<'de>;

                fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    formatter.write_str("any valid JSON value")
                }

                accept_non_string_primitives!(EventProbe);

                fn visit_borrowed_str<E>(self, _: &'de str) -> Result<Self::Value, E> {
                    Ok(EventProbe(None))
                }

                fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                    Ok(EventProbe(None))
                }

                fn visit_string<E>(self, _: String) -> Result<Self::Value, E> {
                    Ok(EventProbe(None))
                }

                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                    let mut event_type = None;
                    while let Some(MapKeyIsType(is_type)) = map.next_key::<MapKeyIsType>()? {
                        if is_type {
                            // 重复键与 serde_json::Value 一致，以后出现的值为准
                            event_type = map.next_value::<OptionalString<'de>>()?.0;
                        } else {
                            map.next_value::<IgnoredAny>()?;
                        }
                    }
                    Ok(EventProbe(event_type))
                }
            }

            deserializer.deserialize_any(ProbeVisitor)
        }
    }

    serde_json::from_slice::<EventProbe<'_>>(bytes).map(|probe| probe.0)
}
