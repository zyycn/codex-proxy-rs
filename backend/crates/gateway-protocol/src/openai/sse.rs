//! SSE 事件解析与编码

use std::fmt;

use serde_json::{Value, json};
use thiserror::Error;

/// 单条 SSE 事件
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    /// 事件名
    pub event: Option<String>,
    /// 数据体
    pub data: String,
    /// 可选 ID
    pub id: Option<String>,
    /// 可选 retry
    pub retry: Option<u64>,
}

/// 保留原始字节与旁路解析结果的 SSE wire 片段
///
/// 通常一个片段就是完整 SSE 帧
/// 单帧超过旁路观测预算时会拆成多个原始片段，
/// 此时 `events` 为空；透明 transport 必须按顺序交付 `raw`，不能从 `events`
/// 反向重建或否决原始数据
#[derive(Clone, PartialEq, Eq)]
pub struct SseFrame {
    raw: Vec<u8>,
    events: Vec<SseEvent>,
}

impl SseFrame {
    fn new(raw: Vec<u8>, events: Vec<SseEvent>) -> Self {
        Self { raw, events }
    }

    /// 返回未经改写的完整 SSE 帧字节
    #[must_use]
    pub fn raw(&self) -> &[u8] {
        &self.raw
    }

    /// 返回从同一原始帧旁路解析出的事件
    #[must_use]
    pub fn events(&self) -> &[SseEvent] {
        &self.events
    }

    /// 拆出原始帧与旁路解析事件
    #[must_use]
    pub fn into_parts(self) -> (Vec<u8>, Vec<SseEvent>) {
        (self.raw, self.events)
    }
}

impl fmt::Debug for SseFrame {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SseFrame")
            .field("raw_len", &self.raw.len())
            .field("events", &self.events)
            .finish()
    }
}

/// 单事件旁路解析缓冲上限
pub const MAX_SSE_EVENT_BUFFER_BYTES: usize = 64 * 1024 * 1024;

/// SSE 流结束标记帧
pub const DONE_SSE_FRAME: &str = "data: [DONE]\n\n";

/// 用于处理任意分块边界的增量 SSE 解码器
#[derive(Debug)]
pub struct SseEventDecoder {
    max_bytes: usize,
    pending: Vec<u8>,
    /// `pending` 中已确认不含帧分隔符的前缀长度
    /// 新数据到达时从该边界
    /// 回退分隔符最大跨界宽度继续扫描，大帧跨多个 chunk 不会被反复重扫
    scanned: usize,
    /// 超大未完成帧已开始直接交付；在遇到帧分隔符前只保留跨 chunk 扫描尾部，
    /// 不再尝试解析该帧
    opaque_frame: bool,
    /// 只有整个 SSE 流的第一条物理行允许携带 UTF-8 BOM
    stream_start: bool,
}

impl Default for SseEventDecoder {
    fn default() -> Self {
        Self::with_max_event_bytes(MAX_SSE_EVENT_BUFFER_BYTES)
    }
}

impl SseEventDecoder {
    /// 按上游合同设置单事件缓冲上限
    #[must_use]
    pub fn with_max_event_bytes(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            pending: Vec::new(),
            scanned: 0,
            opaque_frame: false,
            stream_start: true,
        }
    }

    /// 返回从 `consumed` 起的下一个完整帧结束位置（含分隔符），并推进扫描边界
    fn next_frame_end(&mut self, consumed: usize) -> Option<usize> {
        // `\r\n\r\n` 分隔符可能跨 chunk 边界，扫描起点回退 3 字节
        let from = self.scanned.saturating_sub(3).max(consumed);
        match sse_frame_end(&self.pending[from..]) {
            Some(relative_end) => {
                let end = from + relative_end;
                self.scanned = end;
                Some(end)
            }
            None => {
                self.scanned = self.pending.len();
                None
            }
        }
    }

    fn commit_consumed(&mut self, consumed: usize) {
        if consumed != 0 {
            self.pending.drain(..consumed);
            self.scanned = self.scanned.saturating_sub(consumed);
        }
    }

    fn take_prefix(&mut self, end: usize) -> Vec<u8> {
        let tail = self.pending.split_off(end);
        self.scanned = 0;
        std::mem::replace(&mut self.pending, tail)
    }

    /// 追加一个字节块并返回其中已经完整的事件
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<SseEvent>, SseError> {
        self.pending.extend_from_slice(chunk);
        let mut events = Vec::new();
        let mut consumed = 0usize;

        while let Some(end) = self.next_frame_end(consumed) {
            let frame = std::str::from_utf8(&self.pending[consumed..end])
                .map_err(|error| SseError::ParseError(error.to_string()))?;
            events.extend(parse_sse_events_inner(
                frame,
                self.stream_start,
                self.max_bytes,
            )?);
            self.stream_start = false;
            consumed = end;
        }

        self.commit_consumed(consumed);
        if self.pending.len() > self.max_bytes {
            return Err(SseError::BufferExceeded {
                max_bytes: self.max_bytes,
            });
        }
        Ok(events)
    }

    /// 追加一个字节块，保留每个完整 SSE 帧的原始字节及其旁路解析结果
    ///
    /// 与 [`Self::push`] 相比，此方法仅应由需要原样转发的 transport 使用；普通
    /// 解析路径无需为原始帧额外分配内存
    /// 旁路解析失败时仍保留原始帧，并以空
    /// event 列表表示不可观测，避免观测失败截断客户端字节流
    pub fn push_frames(&mut self, chunk: &[u8]) -> Vec<SseFrame> {
        self.pending.extend_from_slice(chunk);
        let mut frames = Vec::new();
        if self.opaque_frame && !self.finish_opaque_frame(&mut frames) {
            self.flush_opaque_prefix(&mut frames);
            return frames;
        }
        let mut consumed = 0usize;

        while let Some(end) = self.next_frame_end(consumed) {
            // 大帧直接移交原缓冲，只复制较短的尾部，避免长期保留已交付的大块内存
            // 一块内有许多小帧时按偏移推进，避免为每帧搬移整个尾部
            let raw = if consumed == 0 && end >= self.pending.len() - end {
                self.take_prefix(end)
            } else {
                let raw = self.pending[consumed..end].to_vec();
                consumed = end;
                raw
            };
            let events = if raw.len() > self.max_bytes {
                Vec::new()
            } else {
                std::str::from_utf8(&raw)
                    .ok()
                    .and_then(|frame| {
                        parse_sse_events_inner(frame, self.stream_start, self.max_bytes).ok()
                    })
                    .unwrap_or_default()
            };
            self.stream_start = false;
            frames.push(SseFrame::new(raw, events));
        }

        self.commit_consumed(consumed);
        if self.pending.len() > self.max_bytes {
            self.opaque_frame = true;
            self.flush_opaque_prefix(&mut frames);
        }
        frames
    }

    /// 流结束时解析尚未带空行分隔符的最后一帧
    pub fn finish(&mut self) -> Result<Vec<SseEvent>, SseError> {
        self.scanned = 0;
        if self.pending.is_empty() {
            return Ok(Vec::new());
        }
        let pending = std::mem::take(&mut self.pending);
        let frame = std::str::from_utf8(&pending)
            .map_err(|error| SseError::ParseError(error.to_string()))?;
        let events = parse_sse_events_inner(frame, self.stream_start, self.max_bytes)?;
        self.stream_start = false;
        Ok(events)
    }

    /// 在流结束时返回未带空行分隔符的最后一帧及其旁路解析结果
    ///
    /// 与 [`Self::push_frames`] 一致，旁路解析失败不会丢弃原始帧
    pub fn finish_frames(&mut self) -> Vec<SseFrame> {
        self.scanned = 0;
        if self.pending.is_empty() {
            self.opaque_frame = false;
            return Vec::new();
        }
        let raw = std::mem::take(&mut self.pending);
        let events = if self.opaque_frame || raw.len() > self.max_bytes {
            Vec::new()
        } else {
            std::str::from_utf8(&raw)
                .ok()
                .and_then(|frame| {
                    parse_sse_events_inner(frame, self.stream_start, self.max_bytes).ok()
                })
                .unwrap_or_default()
        };
        self.stream_start = false;
        self.opaque_frame = false;
        vec![SseFrame::new(raw, events)]
    }

    /// 继续透明交付一个已超出观测预算的帧，并在分隔符后恢复普通解析
    fn finish_opaque_frame(&mut self, frames: &mut Vec<SseFrame>) -> bool {
        let Some(end) = sse_frame_end(&self.pending) else {
            return false;
        };
        frames.push(SseFrame::new(self.take_prefix(end), Vec::new()));
        self.stream_start = false;
        self.opaque_frame = false;
        true
    }

    /// 仅保留分隔符可能跨 chunk 的最大前缀宽度，其余原始字节立即释放给下游
    fn flush_opaque_prefix(&mut self, frames: &mut Vec<SseFrame>) {
        const SEPARATOR_CROSS_CHUNK_BYTES: usize = 3;
        let emit_len = self
            .pending
            .len()
            .saturating_sub(SEPARATOR_CROSS_CHUNK_BYTES);
        if emit_len == 0 {
            return;
        }
        frames.push(SseFrame::new(self.take_prefix(emit_len), Vec::new()));
        self.stream_start = false;
    }
}

/// 编码 OpenAI Responses `response.failed` SSE 事件
pub fn response_failed_sse_event(error_type: &str, code: &str, message: &str) -> String {
    response_failed_sse_event_with_id(None, error_type, code, message)
}

/// 使用指定 response id 编码 OpenAI Responses `response.failed` SSE 事件
pub fn response_failed_sse_event_with_id(
    response_id: Option<&str>,
    error_type: &str,
    code: &str,
    message: &str,
) -> String {
    let data = response_failed_sse_data_with_id(response_id, error_type, code, message);
    encode_sse_event("response.failed", &data.to_string())
}

/// 构造 OpenAI Responses `response.failed` 的 JSON 数据
pub fn response_failed_sse_data_with_id(
    response_id: Option<&str>,
    error_type: &str,
    code: &str,
    message: &str,
) -> serde_json::Value {
    let error = json!({
        "type": error_type,
        "code": code,
        "message": message,
    });
    let response_id = response_id_or_generated(response_id);
    json!({
        "type": "response.failed",
        "response": {
            "id": response_id,
            "status": "failed",
            "error": error,
        },
        "error": error,
    })
}

/// 将携带嵌套错误的上游事件投影为 OpenAI Responses `response.failed` 数据
///
/// 该投影供客户端 SSE 兼容转换使用
/// 保留原始错误与事件级元数据，并补齐官方 SSE 读取的错误重试头
/// 已有 response 快照只更新失败终态字段
pub fn response_failed_sse_data_from_error_event(
    response: Option<&Value>,
    response_id: Option<&str>,
    error_event: &Value,
) -> Option<Value> {
    let mut event = error_event.as_object()?.clone();
    let mut error = event.remove("error").filter(Value::is_object)?;
    // 官方 WS 先读错误头、再读事件头，SSE 只读 response.error.headers
    // 仅补充有效的等待建议，保留原始日期或秒数，不复制其他事件级响应头
    let seconds = super::events::retry_after_header(&error)
        .is_none()
        .then(|| super::events::retry_after_header(error_event))
        .flatten()
        .map(|(value, _)| value);
    let millis = super::events::event_header(&error, "retry-after-ms")
        .is_none()
        .then(|| super::events::event_header(error_event, "retry-after-ms"))
        .flatten()
        .map(|(value, _)| value);
    for (name, value) in [("retry-after", seconds), ("retry-after-ms", millis)] {
        let Some(value) = value else { continue };
        let headers = error
            .as_object_mut()?
            .entry("headers")
            .or_insert_with(|| json!({}));
        if !headers.is_object() {
            *headers = json!({});
        }
        let headers = headers.as_object_mut()?;
        headers.retain(|key, _| !key.eq_ignore_ascii_case(name));
        headers.insert(name.to_owned(), value.clone());
    }
    let mut response = response
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let has_response_id = response
        .get("id")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.trim().is_empty());
    if !has_response_id {
        response.insert(
            "id".to_owned(),
            Value::String(response_id_or_generated(response_id)),
        );
    }
    response.insert("status".to_owned(), Value::String("failed".to_owned()));
    response.insert("error".to_owned(), error);
    event.insert(
        "type".to_owned(),
        Value::String("response.failed".to_owned()),
    );
    event.insert("response".to_owned(), Value::Object(response));
    Some(Value::Object(event))
}

fn response_id_or_generated(response_id: Option<&str>) -> String {
    response_id
        .filter(|value| !value.trim().is_empty())
        .map_or_else(
            || format!("resp_proxy_{}", uuid::Uuid::new_v4().simple()),
            ToString::to_string,
        )
}

/// 返回下一个完整 SSE 帧结束位置（含分隔符）
pub fn sse_frame_end(bytes: &[u8]) -> Option<usize> {
    // 同一块里的帧通常使用相同换行符，分别查找两种分隔符会反复扫到块尾
    for lf in memchr::memchr_iter(b'\n', bytes) {
        let rest = &bytes[lf + 1..];
        if rest.starts_with(b"\n") {
            return Some(lf + 2);
        }
        if lf > 0 && bytes[lf - 1] == b'\r' && rest.starts_with(b"\r\n") {
            return Some(lf + 3);
        }
    }
    None
}

/// 判断完整 SSE 帧是否是单个 `[DONE]` 控制帧
#[must_use]
pub fn sse_frame_is_done(frame: &str) -> bool {
    let mut data = frame.lines().filter_map(|raw_line| {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let (field, value) = split_sse_field(line);
        (field == "data").then_some(value)
    });
    data.next() == Some("[DONE]") && data.next().is_none()
}

/// 直接借用单行数据帧，控制帧、扩展字段和多行数据交由完整解析器处理
#[must_use]
pub fn single_line_sse_data(frame: &str) -> Option<(Option<&str>, &str)> {
    if frame.len() > MAX_SSE_EVENT_BUFFER_BYTES {
        return None;
    }
    let mut lines = frame
        .lines()
        .map(|line| line.strip_suffix('\r').unwrap_or(line));
    let (field, value) = split_sse_field(lines.next()?);
    let (event, data) = match field {
        "data" => (None, value),
        "event" => {
            let ("data", data) = split_sse_field(lines.next()?) else {
                return None;
            };
            (Some(value), data)
        }
        _ => return None,
    };
    (data != "[DONE]" && lines.all(str::is_empty)).then_some((event, data))
}

/// SSE 解析错误
#[derive(Debug, Error, PartialEq, Eq)]
pub enum SseError {
    /// retry 字段不是合法整数
    #[error("invalid SSE retry value: {0}")]
    InvalidRetry(String),
    /// 单个事件缓冲超过上限
    #[error("SSE buffer exceeded {max_bytes} bytes — aborting stream")]
    BufferExceeded {
        /// 上限字节数
        max_bytes: usize,
    },
    /// 解析错误
    #[error("SSE parse error: {0}")]
    ParseError(String),
}

#[derive(Debug, Default)]
struct EventBuilder {
    event: Option<String>,
    data: String,
    has_data: bool,
    id: Option<String>,
    retry: Option<u64>,
}

impl EventBuilder {
    fn push_data(&mut self, value: &str) {
        if self.has_data {
            self.data.push('\n');
        }
        self.data.push_str(value);
        self.has_data = true;
    }

    fn finish(&mut self) -> Option<SseEvent> {
        if !self.has_data {
            self.event = None;
            self.id = None;
            self.retry = None;
            return None;
        }
        self.has_data = false;
        if self.data == "[DONE]" {
            self.event = None;
            self.id = None;
            self.retry = None;
            self.data.clear();
            return None;
        }
        Some(SseEvent {
            event: self.event.take(),
            data: std::mem::take(&mut self.data),
            id: self.id.take(),
            retry: self.retry.take(),
        })
    }
}

/// 解析 SSE 事件流
pub fn parse_sse_events(input: &str) -> Result<Vec<SseEvent>, SseError> {
    parse_sse_events_inner(input, true, MAX_SSE_EVENT_BUFFER_BYTES)
}

fn parse_sse_events_inner(
    input: &str,
    strip_leading_bom: bool,
    max_bytes: usize,
) -> Result<Vec<SseEvent>, SseError> {
    let mut events = Vec::new();
    let mut builder = EventBuilder::default();
    let mut saw_sse_syntax = false;
    let mut event_buffer_bytes = 0usize;

    for (index, raw_line) in input.lines().enumerate() {
        let raw_line = if strip_leading_bom && index == 0 {
            raw_line.strip_prefix('\u{feff}').unwrap_or(raw_line)
        } else {
            raw_line
        };
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.is_empty() {
            event_buffer_bytes = 0;
            if let Some(event) = builder.finish() {
                events.push(event);
            }
            continue;
        }
        track_event_buffer_bytes(&mut event_buffer_bytes, raw_line, max_bytes)?;
        if line.starts_with(':') {
            saw_sse_syntax = true;
            continue;
        }

        let (field, value) = split_sse_field(line);
        if matches!(field, "event" | "data" | "id" | "retry") {
            saw_sse_syntax = true;
        }
        match field {
            "event" => builder.event = Some(value.to_string()),
            "data" => builder.push_data(value),
            "id" if !value.contains('\0') => builder.id = Some(value.to_string()),
            "retry" => {
                builder.retry = Some(
                    value
                        .parse::<u64>()
                        .map_err(|_| SseError::InvalidRetry(value.to_string()))?,
                );
            }
            _ if builder.has_data && !is_sse_metadata_line(line) => builder.push_data(line),
            _ => {}
        }
    }

    if let Some(event) = builder.finish() {
        events.push(event);
    }
    if events.is_empty() && !saw_sse_syntax && !input.trim().is_empty() {
        events.push(non_sse_response_event(input.trim()));
    }
    Ok(events)
}

/// 编码单条 SSE 事件
pub fn encode_sse_event(event: &str, data: &str) -> String {
    encode_sse_event_with_metadata(event, data, None, None)
}

/// 编码一条完整的 SSE 事件并保留上游 `id` 与 `retry` 元数据
pub fn encode_sse_event_with_metadata(
    event: &str,
    data: &str,
    id: Option<&str>,
    retry: Option<u64>,
) -> String {
    let mut frame = String::new();
    if let Some(id) = id.filter(|id| sse_id_is_representable(id)) {
        frame.push_str("id: ");
        frame.push_str(id);
        frame.push('\n');
    }
    if !event.is_empty() && sse_field_value_is_single_line(event) {
        frame.push_str("event: ");
        frame.push_str(event);
        frame.push('\n');
    }
    if let Some(retry) = retry {
        frame.push_str("retry: ");
        frame.push_str(&retry.to_string());
        frame.push('\n');
    }
    for line in data.split('\n') {
        frame.push_str("data: ");
        frame.push_str(line);
        frame.push('\n');
    }
    frame.push('\n');
    frame
}

fn sse_field_value_is_single_line(value: &str) -> bool {
    !value.contains(['\r', '\n'])
}

fn sse_id_is_representable(value: &str) -> bool {
    sse_field_value_is_single_line(value) && !value.contains('\0')
}

fn track_event_buffer_bytes(
    current_bytes: &mut usize,
    line: &str,
    max_bytes: usize,
) -> Result<(), SseError> {
    let line_separator_bytes = usize::from(*current_bytes != 0);
    *current_bytes = current_bytes
        .saturating_add(line_separator_bytes)
        .saturating_add(line.len());
    if *current_bytes > max_bytes {
        return Err(SseError::BufferExceeded { max_bytes });
    }
    Ok(())
}

fn is_sse_metadata_line(line: &str) -> bool {
    line.starts_with("event:")
        || line.starts_with("data:")
        || line.starts_with("id:")
        || line.starts_with("retry:")
        || line.starts_with(':')
}

fn non_sse_response_event(raw: &str) -> SseEvent {
    let message = non_sse_error_message(raw);
    let data = serde_json::json!({
        "error": {
            "type": "error",
            "code": "non_sse_response",
            "message": message,
        }
    })
    .to_string();
    SseEvent {
        event: Some("error".to_string()),
        data,
        id: None,
        retry: None,
    }
}

fn non_sse_error_message(raw: &str) -> String {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) else {
        return raw.to_string();
    };
    value
        .get("detail")
        .and_then(serde_json::Value::as_str)
        .or_else(|| {
            value
                .pointer("/error/message")
                .and_then(serde_json::Value::as_str)
        })
        .filter(|message| !message.trim().is_empty())
        .unwrap_or(raw)
        .to_string()
}

fn split_sse_field(line: &str) -> (&str, &str) {
    let Some((field, value)) = line.split_once(':') else {
        return (line, "");
    };
    (field, value.strip_prefix(' ').unwrap_or(value))
}
