//! 独立解码 SSE，按 Responses 事件序号校验 SSE 和 WebSocket 的业务帧

use serde_json::Value;

use super::{Check, Verify, matches_text};
use crate::metrics::Timing;

impl Verify<'_> {
    pub(super) fn frame(&mut self, event: &Value) -> Check<()> {
        if event["type"] == "error" {
            let status = event["status"].as_u64().unwrap_or_default();
            let category = match event["error"]["code"].as_str() {
                Some("no_available_provider") => "no_available_provider",
                Some("account_capacity_unavailable") => "account_capacity",
                Some("provider_infrastructure_unavailable") => "provider_infrastructure",
                Some("runtime_configuration_unavailable") => "configuration",
                Some("middleware_capacity_unavailable") => "middleware_capacity",
                Some("server_error") => "server",
                _ => "other",
            };
            return Err(format!("stream_{status}_{category}"));
        }
        let n = self.sequence;
        if self.complete || event["sequence_number"] != n {
            return Err("invalid_sequence".into());
        }
        let chunks = self.config.chunks;
        let expected = match n {
            0 => {
                if event["response"]["id"] != self.response_id {
                    return Err("wrong_id".into());
                }
                self.timing.frame = Some(self.start.elapsed());
                "response.created"
            }
            1 => "response.output_item.added",
            2 => "response.content_part.added",
            _ if n < chunks + 3 => {
                let bytes = self.config.bytes;
                let size = (n - 2) * bytes / chunks - (n - 3) * bytes / chunks;
                if event["item_id"] != self.item_id || !matches_text(&event["delta"], size) {
                    return Err("invalid_delta".into());
                }
                "response.output_text.delta"
            }
            _ if n == chunks + 3 => "response.output_text.done",
            _ if n == chunks + 4 => "response.content_part.done",
            _ if n == chunks + 5 => "response.output_item.done",
            _ => {
                self.response(&event["response"])?;
                self.complete = true;
                "response.completed"
            }
        };
        if event["type"] != expected {
            return Err("invalid_event".into());
        }
        if n == 3 {
            self.timing.token = Some(self.start.elapsed());
            if self.disconnect {
                return Err("disconnected".into());
            }
        }
        self.sequence += 1;
        Ok(())
    }

    pub(super) fn finish(self) -> Check<Timing> {
        if !self.complete {
            return Err("missing_terminal".into());
        }
        Ok(self.timing)
    }

    pub(super) async fn sse(mut self, mut response: reqwest::Response) -> Check<Timing> {
        // 对照夹具的单行 JSON 数据帧，允许 CRLF、注释和跨 HTTP 分片的 UTF-8
        let mut pending = Vec::new();
        let mut data = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| "sse_read")? {
            for part in chunk.split_inclusive(|byte| *byte == b'\n') {
                pending.extend_from_slice(part);
                if pending.len() > self.config.bytes + 65536 {
                    return Err("oversize_frame".into());
                }
                if !part.ends_with(b"\n") {
                    continue;
                }
                pending.pop();
                let line = pending.strip_suffix(b"\r").unwrap_or(&pending);
                if line.is_empty() && !data.is_empty() {
                    if data != b"[DONE]" {
                        let event: Value =
                            serde_json::from_slice(&data).map_err(|_| "invalid_json")?;
                        self.frame(&event)?;
                    } else if !self.complete {
                        return Err("early_done".into());
                    }
                    data.clear();
                } else if let Some(value) = line.strip_prefix(b"data:") {
                    if !data.is_empty() {
                        return Err("unexpected_multiline".into());
                    }
                    data.extend_from_slice(value.trim_ascii());
                }
                pending.clear();
            }
        }
        if !pending.is_empty() || !data.is_empty() {
            return Err("truncated_frame".into());
        }
        self.finish()
    }
}
