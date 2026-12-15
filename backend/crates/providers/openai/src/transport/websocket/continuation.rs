//! 物理 WS 的响应归属与 HTTP 全量输入的增量续接

use std::hash::{Hash, Hasher};

use gateway_core::settings::DEFAULT_CHAT_COMPLETIONS_INCREMENTAL_MIN_BYTES;
use serde_json::Value;

use crate::transport::protocol::{
    responses::CodexResponsesRequest, websocket::websocket_response_completed_id,
};

use super::history::{HistoryItem, fingerprint};

/// `/v1/chat/completions` 翻译请求的 WebSocket 增量续传策略
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ChatCompletionsIncrementalPolicy {
    pub enabled: bool,
    pub min_bytes: u64,
}

impl Default for ChatCompletionsIncrementalPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            min_bytes: DEFAULT_CHAT_COMPLETIONS_INCREMENTAL_MIN_BYTES,
        }
    }
}

#[derive(Default)]
pub(super) struct WebSocketContinuationState {
    latest_response_id: Option<String>,
    history: Option<HttpHistory>,
}

impl WebSocketContinuationState {
    pub(super) fn latest_response_id(&self) -> Option<&str> {
        self.latest_response_id.as_deref()
    }

    pub(super) fn begin_http_request(
        self,
        request: &mut CodexResponsesRequest,
        chat_policy: ChatCompletionsIncrementalPolicy,
    ) -> Self {
        let body = request.body();
        let Some(owner) = request.client_api_key_id.as_deref() else {
            return Self::default();
        };
        if request.store() || !request.generate() || body.contains_key("previous_response_id") {
            return Self::default();
        }
        let mode = if request.chat_completions_translated {
            if !chat_policy.enabled {
                return Self::default();
            }
            let body_bytes = request.client_body_bytes.map_or_else(
                || serde_json::to_vec(body).map_or(0, |raw| raw.len() as u64),
                |len| len as u64,
            );
            if body_bytes < chat_policy.min_bytes {
                return Self::default();
            }
            HistoryMode::ChatCompletions
        } else {
            HistoryMode::Responses
        };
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
            digest: fingerprint((mode.domain_tag(), owner, properties)),
        };
        let Some(Value::Array(items)) = request.body_mut().get_mut("input") else {
            return Self::default();
        };
        let previous = self.history.filter(|last| last.mode == mode);
        let cut = previous
            .as_ref()
            .map_or(0, |last| last.total.count.min(items.len()));
        match mode {
            HistoryMode::Responses => {
                input.extend(items[..cut].iter().map(HistoryItem::Input));
            }
            HistoryMode::ChatCompletions => {
                input.extend_chat_inputs(&items[..cut]);
            }
        }
        let reuse = previous.is_some_and(|last| last.total == input);
        match mode {
            HistoryMode::Responses => {
                input.extend(items[cut..].iter().map(HistoryItem::Input));
            }
            HistoryMode::ChatCompletions => {
                input.extend_chat_inputs(&items[cut..]);
            }
        }
        if reuse && let Some(id) = self.latest_response_id.filter(|id| !id.is_empty()) {
            items.drain(..cut);
            request.set_previous_response_id(Some(id));
        }
        Self {
            latest_response_id: None,
            history: Some(HttpHistory {
                mode,
                input,
                total: input,
                added: 0,
                chat_stream_outputs: Vec::new(),
            }),
        }
    }

    pub(super) fn observe(&mut self, event: Option<&str>, value: &Value) {
        if let Some(history) = &mut self.history {
            match history.mode {
                HistoryMode::Responses => match event {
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
                },
                HistoryMode::ChatCompletions => match event {
                    Some("response.output_item.added") => history.added += 1,
                    Some("response.output_item.done") => {
                        let expected_index = history.chat_stream_outputs.len();
                        if let Some(item) = value.get("item").filter(|i| i.is_object())
                            && value["output_index"].as_u64() == Some(expected_index as u64)
                        {
                            history.chat_stream_outputs.push(item.clone());
                        } else {
                            self.history = None;
                        }
                    }
                    Some("response.completed") => {
                        let output_slice = value
                            .pointer("/response/output")
                            .and_then(Value::as_array)
                            .filter(|arr| !arr.is_empty())
                            .map(Vec::as_slice);
                        let resolved = match output_slice {
                            Some(output)
                                if output.len()
                                    >= history.added.max(history.chat_stream_outputs.len()) =>
                            {
                                Some(output)
                            }
                            Some(_) => None,
                            None if history.chat_stream_outputs.len() >= history.added => {
                                Some(history.chat_stream_outputs.as_slice())
                            }
                            None => None,
                        };
                        if let Some(output) = resolved
                            && let Some(projected) = project_chat_output_items(output)
                        {
                            history.total = history.input;
                            for item in projected {
                                history.total.push_chat_item(item);
                            }
                        } else {
                            self.history = None;
                        }
                    }
                    Some("response.incomplete") => self.history = None,
                    _ => {}
                },
            }
        }
        if matches!(event, Some("response.completed" | "response.incomplete")) {
            self.latest_response_id = websocket_response_completed_id(value);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HistoryMode {
    Responses,
    ChatCompletions,
}

impl HistoryMode {
    const fn domain_tag(self) -> u8 {
        match self {
            Self::Responses => 0,
            Self::ChatCompletions => 1,
        }
    }
}

struct HttpHistory {
    mode: HistoryMode,
    input: Prefix,
    total: Prefix,
    added: usize,
    chat_stream_outputs: Vec<Value>,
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

    fn extend_chat_inputs(&mut self, items: &[Value]) {
        for item in items {
            self.push_chat_item(project_chat_input_item(item));
        }
    }

    fn push_chat_item(&mut self, item: ChatCanonicalItem<'_>) {
        self.digest = fingerprint((self.digest, item));
        self.count += 1;
    }
}

/// `/v1/chat/completions` 往返历史项的规范化摘要投影：
/// 跳过客户端不可见的 `reasoning`、忽略合成 ID (`msg_chat_*`) 与上游内部字段 (`status`/`phase`/`encrypted_content`)，
/// 其余内容与工具调用参数保持 100% 严格比对。
enum ChatCanonicalItem<'a> {
    AssistantMessage {
        text: String,
        refusal: String,
    },
    ToolCall {
        kind: &'a str,
        call_id: &'a str,
        name: &'a str,
        payload: &'a str,
    },
    RawInput(&'a Value),
}

impl Hash for ChatCanonicalItem<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self {
            Self::AssistantMessage { text, refusal } => {
                10_u8.hash(state);
                text.hash(state);
                refusal.hash(state);
            }
            Self::ToolCall {
                kind,
                call_id,
                name,
                payload,
            } => {
                11_u8.hash(state);
                kind.hash(state);
                call_id.hash(state);
                name.hash(state);
                payload.hash(state);
            }
            Self::RawInput(value) => {
                12_u8.hash(state);
                HistoryItem::Input(value).hash(state);
            }
        }
    }
}

fn project_chat_input_item(item: &Value) -> ChatCanonicalItem<'_> {
    let kind = item.get("type").and_then(Value::as_str).unwrap_or_default();
    match kind {
        "message" if item.get("role").and_then(Value::as_str) == Some("assistant") => {
            let mut text = String::new();
            let mut refusal = String::new();
            if let Some(parts) = item.get("content").and_then(Value::as_array) {
                for part in parts {
                    match part.get("type").and_then(Value::as_str) {
                        Some("output_text" | "text") => {
                            if let Some(t) = part.get("text").and_then(Value::as_str) {
                                text.push_str(t);
                            }
                        }
                        Some("refusal") => {
                            if let Some(r) = part.get("refusal").and_then(Value::as_str) {
                                refusal.push_str(r);
                            }
                        }
                        _ => return ChatCanonicalItem::RawInput(item),
                    }
                }
            }
            ChatCanonicalItem::AssistantMessage { text, refusal }
        }
        "function_call" => {
            if let (Some(call_id), Some(name), Some(arguments)) = (
                item.get("call_id").and_then(Value::as_str),
                item.get("name").and_then(Value::as_str),
                item.get("arguments").and_then(Value::as_str),
            ) {
                ChatCanonicalItem::ToolCall {
                    kind: "function_call",
                    call_id,
                    name,
                    payload: arguments,
                }
            } else {
                ChatCanonicalItem::RawInput(item)
            }
        }
        "custom_tool_call" => {
            if let (Some(call_id), Some(name), Some(input)) = (
                item.get("call_id").and_then(Value::as_str),
                item.get("name").and_then(Value::as_str),
                item.get("input").and_then(Value::as_str),
            ) {
                ChatCanonicalItem::ToolCall {
                    kind: "custom_tool_call",
                    call_id,
                    name,
                    payload: input,
                }
            } else {
                ChatCanonicalItem::RawInput(item)
            }
        }
        _ => ChatCanonicalItem::RawInput(item),
    }
}

/// 将上游 Responses `output` 数组投影为 Chat Completions 客户端下一轮回传的规范化项序列。
/// 若遇到 Chat Completions 协议无法无损往返的输出类型（如 `web_search_call`），返回 `None` 触发安全全量回退。
fn project_chat_output_items(output: &[Value]) -> Option<Vec<ChatCanonicalItem<'_>>> {
    let mut merged_text = String::new();
    let mut merged_refusal = String::new();
    let mut tool_calls = Vec::new();

    for item in output {
        let kind = item.get("type").and_then(Value::as_str)?;
        match kind {
            "reasoning" => {}
            "message" => {
                if item.get("role").and_then(Value::as_str) != Some("assistant") {
                    return None;
                }
                let parts = item.get("content").and_then(Value::as_array)?;
                for part in parts {
                    match part.get("type").and_then(Value::as_str) {
                        Some("output_text") => {
                            merged_text.push_str(part.get("text").and_then(Value::as_str)?);
                        }
                        Some("refusal") => {
                            merged_refusal.push_str(part.get("refusal").and_then(Value::as_str)?);
                        }
                        _ => return None,
                    }
                }
            }
            "function_call" => {
                tool_calls.push(ChatCanonicalItem::ToolCall {
                    kind: "function_call",
                    call_id: item.get("call_id").and_then(Value::as_str)?,
                    name: item.get("name").and_then(Value::as_str)?,
                    payload: item.get("arguments").and_then(Value::as_str)?,
                });
            }
            "custom_tool_call" => {
                tool_calls.push(ChatCanonicalItem::ToolCall {
                    kind: "custom_tool_call",
                    call_id: item.get("call_id").and_then(Value::as_str)?,
                    name: item.get("name").and_then(Value::as_str)?,
                    payload: item.get("input").and_then(Value::as_str)?,
                });
            }
            _ => return None,
        }
    }

    let mut projected = Vec::with_capacity(tool_calls.len() + 1);
    if !merged_text.is_empty() || !merged_refusal.is_empty() {
        projected.push(ChatCanonicalItem::AssistantMessage {
            text: merged_text,
            refusal: merged_refusal,
        });
    }
    projected.extend(tool_calls);
    Some(projected)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn chat_request(items: Value, body_bytes: usize) -> CodexResponsesRequest {
        let mut req = CodexResponsesRequest::from_body(
            json!({
                "model": "gpt-6.3-astra",
                "stream": true,
                "store": false,
                "input": items,
            })
            .as_object()
            .expect("object")
            .clone(),
        );
        req.client_api_key_id = Some("key_1".to_owned());
        req.chat_completions_translated = true;
        req.client_body_bytes = Some(body_bytes);
        req
    }

    #[test]
    fn chat_incremental_skipped_when_disabled_or_below_min_bytes() {
        let policy_off = ChatCompletionsIncrementalPolicy {
            enabled: false,
            min_bytes: 1_048_576,
        };
        let mut turn1 = chat_request(
            json!([{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}]),
            2_000_000,
        );
        let mut state =
            WebSocketContinuationState::default().begin_http_request(&mut turn1, policy_off);
        state.observe(
            Some("response.completed"),
            &json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_1",
                    "output": [{"type": "message", "id": "msg_1", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": "hello"}]}]
                }
            }),
        );
        let mut turn2 = chat_request(
            json!([
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]},
                {"type": "message", "id": "msg_chat_1", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": "hello", "annotations": []}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "next"}]}
            ]),
            2_000_000,
        );
        let _ = state.begin_http_request(&mut turn2, policy_off);
        assert_eq!(turn2.previous_response_id(), None);
        assert_eq!(turn2.body()["input"].as_array().unwrap().len(), 3);

        let policy_on = ChatCompletionsIncrementalPolicy {
            enabled: true,
            min_bytes: 1_048_576,
        };
        let mut small_turn1 = chat_request(
            json!([{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}]),
            82_000,
        );
        let mut state =
            WebSocketContinuationState::default().begin_http_request(&mut small_turn1, policy_on);
        state.observe(
            Some("response.completed"),
            &json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_small",
                    "output": [{"type": "message", "id": "msg_1", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": "hello"}]}]
                }
            }),
        );
        let mut small_turn2 = chat_request(
            json!([
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]},
                {"type": "message", "id": "msg_chat_1", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": "hello", "annotations": []}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "next"}]}
            ]),
            90_000,
        );
        let _ = state.begin_http_request(&mut small_turn2, policy_on);
        assert_eq!(small_turn2.previous_response_id(), None);
        assert_eq!(small_turn2.body()["input"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn chat_incremental_rewrites_large_multi_turn_with_reasoning_and_tool_calls() {
        let policy = ChatCompletionsIncrementalPolicy {
            enabled: true,
            min_bytes: 1_048_576,
        };
        let mut turn1 = chat_request(
            json!([
                {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "sys"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "check file"}]}
            ]),
            1_200_000,
        );
        let mut state =
            WebSocketContinuationState::default().begin_http_request(&mut turn1, policy);
        assert_eq!(turn1.previous_response_id(), None);

        state.observe(
            Some("response.completed"),
            &json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_turn1",
                    "output": [
                        {"type": "reasoning", "id": "rs_1", "summary": [{"type": "summary_text", "text": "thinking"}], "encrypted_content": "enc"},
                        {"type": "message", "id": "msg_upstream_1", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": "Checking now", "annotations": []}]},
                        {"type": "function_call", "id": "fc_upstream_1", "status": "completed", "call_id": "call_1", "name": "read_file", "arguments": "{\"path\":\"a.rs\"}"}
                    ]
                }
            }),
        );

        let mut turn2 = chat_request(
            json!([
                {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "sys"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "check file"}]},
                {"type": "message", "id": "msg_chat_2", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": "Checking now", "annotations": []}]},
                {"type": "function_call", "call_id": "call_1", "name": "read_file", "arguments": "{\"path\":\"a.rs\"}"},
                {"type": "function_call_output", "call_id": "call_1", "output": "fn main() {}"}
            ]),
            1_500_000,
        );
        let _ = state.begin_http_request(&mut turn2, policy);
        assert_eq!(turn2.previous_response_id(), Some("resp_turn1"));
        let remaining = turn2.body()["input"].as_array().unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0]["type"], "function_call_output");
        assert_eq!(remaining[0]["call_id"], "call_1");
    }

    #[test]
    fn chat_incremental_falls_back_to_full_when_history_is_mutated() {
        let policy = ChatCompletionsIncrementalPolicy {
            enabled: true,
            min_bytes: 1_048_576,
        };
        let mut turn1 = chat_request(
            json!([{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}]),
            1_200_000,
        );
        let mut state =
            WebSocketContinuationState::default().begin_http_request(&mut turn1, policy);
        state.observe(
            Some("response.completed"),
            &json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_turn1",
                    "output": [{"type": "message", "id": "msg_1", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": "original answer"}]}]
                }
            }),
        );

        // 客户端改写了上一轮 assistant 回复 -> 必须安全回退全量发送
        let mut turn2 = chat_request(
            json!([
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]},
                {"type": "message", "id": "msg_chat_1", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": "edited answer", "annotations": []}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "follow up"}]}
            ]),
            1_500_000,
        );
        let _ = state.begin_http_request(&mut turn2, policy);
        assert_eq!(turn2.previous_response_id(), None);
        assert_eq!(turn2.body()["input"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn chat_incremental_falls_back_when_output_contains_unsupported_item() {
        let policy = ChatCompletionsIncrementalPolicy {
            enabled: true,
            min_bytes: 1_048_576,
        };
        let mut turn1 = chat_request(
            json!([{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "search"}]}]),
            1_200_000,
        );
        let mut state =
            WebSocketContinuationState::default().begin_http_request(&mut turn1, policy);
        state.observe(
            Some("response.completed"),
            &json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_ws",
                    "output": [
                        {"type": "web_search_call", "id": "ws_1", "status": "completed", "action": {"type": "search", "query": "rust"}},
                        {"type": "message", "id": "msg_1", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": "done"}]}
                    ]
                }
            }),
        );
        let mut turn2 = chat_request(
            json!([
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "search"}]},
                {"type": "message", "id": "msg_chat_1", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": "done", "annotations": []}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "more"}]}
            ]),
            1_500_000,
        );
        let _ = state.begin_http_request(&mut turn2, policy);
        assert_eq!(turn2.previous_response_id(), None);
        assert_eq!(turn2.body()["input"].as_array().unwrap().len(), 3);
    }
}
