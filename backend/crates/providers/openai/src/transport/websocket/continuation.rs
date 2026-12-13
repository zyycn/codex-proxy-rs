//! 物理 WS 的响应归属与 HTTP 全量输入的增量续接

use serde_json::Value;

use crate::transport::protocol::{
    responses::CodexResponsesRequest, websocket::websocket_response_completed_id,
};

use super::history::{HistoryItem, fingerprint};

#[derive(Default)]
pub(super) struct WebSocketContinuationState {
    latest_response_id: Option<String>,
    pub(super) resume_after_output_limit: bool,
    history: Option<HttpHistory>,
}

impl WebSocketContinuationState {
    pub(super) fn latest_response_id(&self) -> Option<&str> {
        self.latest_response_id.as_deref()
    }

    pub(super) fn begin_http_request(self, request: &mut CodexResponsesRequest) -> Self {
        let body = request.body();
        let Some(owner) = request.client_api_key_id.as_deref() else {
            return Self::default();
        };
        if request.store() || !request.generate() || body.contains_key("previous_response_id") {
            return Self::default();
        }
        // 对齐 Codex 的 responses_request_properties_mismatch，仅比较它用来判定续接的属性
        let properties = [
            "model",
            "tools",
            "tool_choice",
            "parallel_tool_calls",
            "reasoning",
            "store",
            "stream",
            "include",
            "service_tier",
            "prompt_cache_key",
            "prompt_cache_options",
            "text",
        ]
        .map(|field| body.get(field).unwrap_or(&Value::Null));
        let mut input = Prefix {
            count: 0,
            digest: fingerprint((owner, properties)),
        };
        let Some(Value::Array(items)) = request.body_mut().get_mut("input") else {
            return Self::default();
        };
        let cut = self
            .history
            .as_ref()
            .map_or(0, |last| last.total.count.min(items.len()));
        input.extend(items[..cut].iter().map(HistoryItem::Input));
        let reuse = self.history.is_some_and(|last| last.total == input);
        input.extend(items[cut..].iter().map(HistoryItem::Input));
        if reuse && let Some(id) = self.latest_response_id.filter(|id| !id.is_empty()) {
            items.drain(..cut);
            request.set_previous_response_id(Some(id));
        }
        Self {
            resume_after_output_limit: false,
            latest_response_id: None,
            history: Some(HttpHistory {
                input,
                total: input,
                added: 0,
            }),
        }
    }

    pub(super) fn observe(&mut self, event: Option<&str>, value: &Value) {
        if let Some(history) = &mut self.history {
            match event {
                Some("response.output_item.added") => history.added += 1,
                Some("response.output_item.done") => {
                    let index = history.total.count - history.input.count;
                    if let Some(item) = value.get("item").filter(|i| i.is_object())
                        && value["output_index"].as_u64() == Some(index as u64)
                    {
                        history.total.push(HistoryItem::Output(item));
                    } else {
                        self.history = None;
                    }
                }
                Some("response.completed") => {
                    // 完整终态优先；省略输出的终态只采用连续完成的流式项
                    if let Some(output) =
                        value.pointer("/response/output").and_then(Value::as_array)
                        && !output.is_empty()
                    {
                        let observed = history.total.count - history.input.count;
                        if output.len() < history.added.max(observed) {
                            self.history = None;
                        } else {
                            history.total = history.input;
                            history.total.extend(output.iter().map(HistoryItem::Output));
                        }
                    } else if history.total.count - history.input.count < history.added {
                        self.history = None;
                    }
                }
                Some("response.incomplete") => self.history = None,
                _ => {}
            }
        }
        if !matches!(event, Some("response.completed" | "response.incomplete")) {
            return;
        }
        if let Some(id) = websocket_response_completed_id(value) {
            self.latest_response_id = Some(id);
        } else if self.resume_after_output_limit
            && let Some(id) = crate::transport::siwc::output_limit_id(value)
        {
            self.latest_response_id = Some(id.to_owned());
        }
    }
}

struct HttpHistory {
    input: Prefix,
    total: Prefix,
    added: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Prefix {
    count: usize,
    digest: [u8; 32],
}

impl Prefix {
    fn extend<'a>(&mut self, items: impl IntoIterator<Item = HistoryItem<'a>>) {
        for item in items {
            self.push(item);
        }
    }

    fn push(&mut self, item: HistoryItem<'_>) {
        self.digest = fingerprint((self.digest, item));
        self.count += 1;
    }
}
