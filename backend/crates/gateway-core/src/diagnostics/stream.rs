//! 仅用于观测的有界 SSE 分帧；超过限额时明确记缺口，不影响实际协议解析

use serde_json::json;

use super::TraceContext;

const MAX_FRAME_BYTES: usize = 128 * 1024;

/// 同一 exchange 持有一个 observer，跨 HTTP chunk 拼接完整事件
pub struct StreamCapture {
    trace: TraceContext,
    line: Vec<u8>,
    data: Vec<u8>,
    event_name: String,
    has_event_name: bool,
    previous_cr: bool,
    first_line: bool,
    skipping_line: bool,
    skipping_event: bool,
    finished: bool,
}

impl StreamCapture {
    #[must_use]
    pub fn new(trace: TraceContext) -> Self {
        Self {
            trace,
            line: Vec::new(),
            data: Vec::new(),
            event_name: String::new(),
            has_event_name: false,
            previous_cr: false,
            first_line: true,
            skipping_line: false,
            skipping_event: false,
            finished: false,
        }
    }

    pub fn push(&mut self, mut bytes: &[u8]) {
        if !self.trace.is_enabled() {
            return;
        }
        self.trace.dump("upstream.chunk", bytes);
        if bytes.is_empty() {
            return;
        }
        if self.previous_cr {
            self.previous_cr = false;
            if let Some(rest) = bytes.strip_prefix(b"\n") {
                bytes = rest;
            }
        }
        while !bytes.is_empty() {
            if let Some(end) = bytes.iter().position(|byte| matches!(*byte, b'\n' | b'\r')) {
                self.append_line(&bytes[..end]);
                if !self.skipping_line {
                    self.line();
                }
                self.line.clear();
                self.skipping_line = false;
                if bytes[end] == b'\r' {
                    if bytes.get(end + 1) == Some(&b'\n') {
                        bytes = &bytes[end + 2..];
                    } else {
                        self.previous_cr = end + 1 == bytes.len();
                        bytes = &bytes[end + 1..];
                    }
                } else {
                    bytes = &bytes[end + 1..];
                }
            } else {
                self.append_line(bytes);
                break;
            }
        }
    }

    fn append_line(&mut self, bytes: &[u8]) {
        if self.skipping_line || bytes.is_empty() {
            return;
        }
        if bytes.len() <= MAX_FRAME_BYTES - self.line.len() {
            self.line.extend_from_slice(bytes);
        } else {
            self.trace.record(
                "capture.gap",
                json!({"reason": "line_size_limit", "limitBytes": MAX_FRAME_BYTES}),
            );
            self.line.clear();
            self.skipping_line = true;
            self.skipping_event = true;
            self.data.clear();
        }
    }

    pub fn finish(&mut self) {
        if self.finished {
            return;
        }
        let partial_frame = !self.line.is_empty()
            || !self.data.is_empty()
            || self.skipping_event
            || self.skipping_line;
        if !self.line.is_empty() && !self.skipping_line {
            self.line();
        }
        if !self.data.is_empty() && !self.skipping_event {
            self.trace.capture_named_event(
                "upstream.event",
                &self.data,
                self.has_event_name.then_some(self.event_name.as_str()),
            );
        }
        self.trace
            .record("upstream.eof", json!({"partialFrame": partial_frame}));
        self.finished = true;
    }

    fn line(&mut self) {
        let line = if self.first_line {
            self.first_line = false;
            self.line
                .strip_prefix(b"\xef\xbb\xbf")
                .unwrap_or(&self.line)
        } else {
            &self.line
        };
        if line.is_empty() {
            if !self.data.is_empty() && !self.skipping_event {
                self.trace.capture_named_event(
                    "upstream.event",
                    &self.data,
                    self.has_event_name.then_some(self.event_name.as_str()),
                );
            }
            self.data.clear();
            self.event_name.clear();
            self.has_event_name = false;
            self.skipping_event = false;
        } else if let Some(name) = line.strip_prefix(b"event:") {
            self.event_name.clear();
            self.event_name.extend(
                String::from_utf8_lossy(name)
                    .trim()
                    .chars()
                    .take(128)
                    .map(|c| if c.is_control() { ' ' } else { c }),
            );
            self.has_event_name = true;
        } else if let Some(data) = line.strip_prefix(b"data:") {
            let data = data.strip_prefix(b" ").unwrap_or(data);
            if self.skipping_event {
                return;
            }
            if self.data.len() + data.len() + 1 > MAX_FRAME_BYTES {
                self.trace.record(
                    "capture.gap",
                    json!({"reason": "event_size_limit", "limitBytes": MAX_FRAME_BYTES}),
                );
                self.data.clear();
                self.skipping_event = true;
            } else {
                if !self.data.is_empty() {
                    self.data.push(b'\n');
                }
                self.data.extend_from_slice(data);
            }
        }
    }
}

impl Drop for StreamCapture {
    fn drop(&mut self) {
        if !self.finished {
            self.trace.record(
                "upstream.reader.dropped",
                json!({
                    "partialBytes": self.line.len() + self.data.len(),
                    "captureIncomplete": self.skipping_event || self.skipping_line,
                }),
            );
        }
    }
}
