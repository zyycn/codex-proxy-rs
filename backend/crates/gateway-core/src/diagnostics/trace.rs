//! 首部与最近事件同时保留，流式 delta 合并，所有淘汰均有计数

use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::{
    Value, json,
    value::{RawValue, to_raw_value},
};

use crate::error::ProviderError;

use super::capture::{bounded, diagnostic_event_json, diagnostic_event_type, known_event_type};
use super::{body_fingerprint, diagnostic_headers};

/// 完整诊断快照的编码上限，生产者与持久化适配器共用
pub const MAX_TRACE_SNAPSHOT_BYTES: usize = 128 * 1024;

const MAX_EVENTS: usize = 128;
const MAX_JSON_INSPECTION_BYTES: usize = 128 * 1024;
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
    phase_count: usize,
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
    data: Box<RawValue>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    phases: Vec<TracePhase>,
    #[serde(skip)]
    event_type: Option<Value>,
    #[serde(skip)]
    bytes: usize,
    #[serde(skip)]
    evidence: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TracePhase {
    sequence: u64,
    elapsed_ms: u64,
    stage: &'static str,
    data: Box<RawValue>,
}

/// 只由所属时间线签发，后续阶段按原始序号归入同一条记录
pub struct TraceSpan {
    context: TraceContext,
    sequence: u64,
}

impl TraceSpan {
    /// 后续阶段沿用首事件的尝试与交换边界，即使已淘汰也保留日志和丢弃计数
    pub fn record(&self, stage: &'static str, facts: &impl Serialize) {
        let Some(state) = &self.context.state else {
            return;
        };
        let data = span_data(facts);
        let mut state = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (sequence, elapsed_ms) = state.advance(stage);
        tracing::info!(target: "request_trace", request_id = %state.request_id,
            attempt_index = self.context.attempt_index, exchange_id = self.context.exchange_id,
            sequence, elapsed_ms, stage, parent_sequence = self.sequence, data = %data, "request trace");
        let Some(event) = state
            .events
            .iter_mut()
            .rev()
            .find(|e| e.sequence == self.sequence)
        else {
            state.dropped_events += 1;
            return;
        };
        let bytes = data.get().len() + stage.len() + 96;
        event.phases.push(TracePhase {
            sequence,
            elapsed_ms,
            stage,
            data,
        });
        event.bytes += bytes;
        event.count += 1;
        event.last_sequence = sequence;
        event.last_elapsed_ms = elapsed_ms;
        state.bytes += bytes;
        state.phase_count += 1;
        state.enforce_limits();
    }
}

fn span_data(facts: &impl Serialize) -> Box<RawValue> {
    match to_raw_value(facts) {
        Ok(data) if data.get().len() <= MAX_DATA_BYTES => data,
        _ => RawValue::from_string(r#"{"truncated":true}"#.into()).expect("固定的截断标记"),
    }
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

    // Provider 在路由后才能提供轮次摘要，先前的中间件与策略事件必须保留
    pub(crate) fn attach_turn_hash(&self, turn_hash: Option<&str>) {
        if let (Some(state), Some(hash)) = (&self.state, turn_hash) {
            state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .turn_hash = Some(hash.to_owned());
        }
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
                phase_count: 0,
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

    /// 一次调用占一个普通事件，后续阶段与首事件共享淘汰边界
    pub fn record_span(&self, stage: &'static str, facts: &impl Serialize) -> Option<TraceSpan> {
        let state = self.state.as_ref()?;
        let data = span_data(facts);
        let mut state = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let sequence = state.insert(self, stage, data, None, false);
        Some(TraceSpan {
            context: self.clone(),
            sequence,
        })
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

    /// 记录响应正文和传输事件，包括未知事件和 metadata
    /// 原文仅在现有 request_dump 开关打开时写入其独立文件
    pub fn capture(&self, stage: &'static str, bytes: &[u8]) {
        self.dump(stage, bytes);
        self.capture_named_event(stage, bytes, None);
    }

    /// 请求只记录当前传输阶段的字节数，显式开启原文转储时沿用独立出口
    pub fn capture_request(&self, stage: &'static str, bytes: &[u8]) {
        if self.is_enabled() {
            self.dump(stage, bytes);
            self.record(stage, json!({"body": {"bytes": bytes.len()}}));
        }
    }

    /// 已转储原始数据时，只提取完整事件的安全摘要
    pub fn capture_named_event(&self, stage: &'static str, bytes: &[u8], name: Option<&str>) {
        if !self.inspect_body(stage, bytes) {
            return;
        }
        if let Some(event_type) = probe_delta_event(bytes, name) {
            self.record_delta(stage, bytes, event_type, true);
            return;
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
            self.record("capture.gap", json!({
                "reason": "json_inspection_size_limit", "stage": stage, "body": body_fingerprint(bytes)
            }));
            return false;
        }
        true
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
        if let Some(event_type) = event_type.filter(|kind| kind.ends_with(".delta")) {
            self.record_delta(stage, bytes, event_type, parsed.is_some());
            return;
        }
        let data = json!({
            "body": body_fingerprint(bytes),
            "eventType": event_type.map(diagnostic_event_type),
            "jsonValid": parsed.is_some(),
            "metadata": parsed.map(|value| diagnostic_event_json(value, stage)),
        });
        self.push(stage, data, false);
    }

    fn record_delta(&self, stage: &'static str, bytes: &[u8], event_type: &str, json_valid: bool) {
        let (merged, kind) = self.merge_delta_by_name(stage, event_type);
        if merged {
            return;
        }
        let kind = kind.unwrap_or_else(|| diagnostic_event_type(event_type));
        self.push(
            stage,
            json!({
                "body": body_fingerprint(bytes),
                "eventType": kind,
                "jsonValid": json_valid,
                "metadata": null,
            }),
            true,
        );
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
        serde_json::from_str(&self.snapshot_json()?).ok()
    }

    /// 直接借用事件编码，长度校验与终态写入复用同一份文本
    #[must_use]
    pub fn snapshot_json(&self) -> Option<String> {
        let mut state = self
            .state
            .as_ref()?
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            let snapshot = serde_json::to_string(&state.snapshot()).ok()?;
            if snapshot.len() <= MAX_TRACE_SNAPSHOT_BYTES {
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
        let Ok(mut encoded) = to_raw_value(&data) else {
            return;
        };
        if encoded.get().len() > data_limit {
            let mut summary =
                json!({"truncated": true, "summary": body_fingerprint(encoded.get().as_bytes())});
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
            let Ok(summary) = to_raw_value(&data) else {
                return;
            };
            encoded = summary;
        }
        let mut state = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // 准备首帧期间其他任务仍可能写入同一时间线
        if coalesce && state.merge_delta(self, stage, data.get("eventType")) {
            return;
        }
        let event_type = data.get_mut("eventType").map(Value::take);
        state.insert(self, stage, encoded, event_type, evidence);
    }
}

impl TraceState {
    fn insert(
        &mut self,
        context: &TraceContext,
        stage: &'static str,
        data: Box<RawValue>,
        event_type: Option<Value>,
        evidence: bool,
    ) -> u64 {
        let (sequence, elapsed_ms) = self.advance(stage);
        // 普通日志只输出有界安全事实；进程意外退出时仍可按 ID 检索已发生阶段
        tracing::info!(target: "request_trace", request_id = %self.request_id,
            attempt_index = context.attempt_index, exchange_id = context.exchange_id,
            sequence, elapsed_ms, stage, data = %data, "request trace");
        let bytes = data.get().len() + 256;
        self.bytes += bytes;
        if evidence {
            self.evidence_bytes += bytes;
            self.evidence_events += 1;
        }
        self.events.push_back(TraceEvent {
            sequence,
            last_sequence: sequence,
            elapsed_ms,
            last_elapsed_ms: elapsed_ms,
            attempt_index: context.attempt_index,
            exchange_id: context.exchange_id,
            stage,
            count: 1,
            data,
            phases: Vec::new(),
            event_type,
            bytes,
            evidence,
        });
        self.enforce_limits();
        sequence
    }

    fn enforce_limits(&mut self) {
        while self.events.len() + self.phase_count > MAX_EVENTS
            || self.bytes.saturating_sub(self.evidence_bytes) > MAX_BUFFER_BYTES
            || self.evidence_bytes > MAX_EVIDENCE_BUFFER_BYTES
            || self.evidence_events > MAX_EVIDENCE_EVENTS
        {
            if self.evidence_bytes > MAX_EVIDENCE_BUFFER_BYTES
                || self.evidence_events > MAX_EVIDENCE_EVENTS
            {
                if let Some(index) = evidence_eviction_index(self) {
                    remove_event(self, index);
                }
                continue;
            }
            // 相比流中间的常规事件，优先保留失败与重试决策
            // 关键事实使用独立预算，只有自身超限才会淘汰
            if let Some(index) = regular_eviction_index(self) {
                remove_event(self, index);
            } else {
                break;
            }
        }
    }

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
        if !matches_kind(self.events[index].event_type.as_ref()) {
            return false;
        }
        let (sequence, elapsed_ms) = self.advance(stage);
        let last = &mut self.events[index];
        last.count += 1;
        last.last_sequence = sequence;
        last.last_elapsed_ms = elapsed_ms;
        true
    }

    fn snapshot(&self) -> Snapshot<'_> {
        Snapshot {
            schema_version: 3,
            request_id: &self.request_id,
            turn_hash: self.turn_hash.as_deref(),
            started_at_unix_ms: self.started_at_ms,
            total_events: self.sequence,
            dropped_events: self.dropped_events,
            max_events: MAX_EVENTS,
            capture_mode: "sanitized",
            events: &self.events,
            wire_dump_enabled: tracing::enabled!(target: "request_dump", tracing::Level::INFO),
            wire_frames: self.wire_frames,
            wire_bytes: self.wire_bytes,
            max_buffer_bytes: MAX_BUFFER_BYTES + MAX_EVIDENCE_BUFFER_BYTES,
            head_events: HEAD_EVENTS,
            max_evidence_events: MAX_EVIDENCE_EVENTS,
            max_evidence_data_bytes: MAX_EVIDENCE_DATA_BYTES,
            max_evidence_buffer_bytes: MAX_EVIDENCE_BUFFER_BYTES,
            dropped_evidence_events: self.dropped_evidence_events,
            stage_counts: &self.stage_counts,
            stage_count_overflow: self.stage_count_overflow,
            snapshot_boundary: "execution_finalization",
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot<'a> {
    schema_version: u32,
    request_id: &'a str,
    turn_hash: Option<&'a str>,
    started_at_unix_ms: u128,
    total_events: u64,
    dropped_events: u64,
    max_events: usize,
    capture_mode: &'static str,
    events: &'a VecDeque<TraceEvent>,
    wire_dump_enabled: bool,
    wire_frames: u64,
    wire_bytes: u64,
    max_buffer_bytes: usize,
    head_events: usize,
    max_evidence_events: usize,
    max_evidence_data_bytes: usize,
    max_evidence_buffer_bytes: usize,
    dropped_evidence_events: u64,
    stage_counts: &'a BTreeMap<&'static str, u64>,
    stage_count_overflow: u64,
    snapshot_boundary: &'static str,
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
        state.phase_count -= event.phases.len();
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
            | "upstream.selected"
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

// 仅借用顶层 type，重复键、非字符串及探测错误交给 Value 按原规则判断
fn probe_delta_event<'a>(bytes: &'a [u8], name: Option<&'a str>) -> Option<&'a str> {
    #[derive(Deserialize)]
    struct Event<'a> {
        #[serde(rename = "type", borrow)]
        kind: Option<&'a str>,
    }

    let json = std::str::from_utf8(bytes).ok()?;
    if !json.trim_ascii_start().starts_with('{')
        || !(name.is_some_and(|kind| kind.ends_with(".delta")) || json.contains(".delta"))
    {
        return None;
    }

    // IgnoredAny 不检查 Unicode 代理对、Value 特殊键及递归上限
    // 左括号数是嵌套深度的上界，连字符串里的括号一起计入，接近上限时回退
    let containers = json.bytes().filter(|b| matches!(b, b'{' | b'[')).count();
    if containers >= 128 || json.contains(r"\u") || json.contains('$') {
        return None;
    }
    serde_json::from_str::<Event<'_>>(json)
        .ok()?
        .kind
        .or(name)
        .filter(|kind| kind.ends_with(".delta"))
}
