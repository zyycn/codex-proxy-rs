//! 物理 WS 的响应归属与 HTTP 全量输入的增量续接

use std::{
    collections::BTreeMap,
    hash::{Hash, Hasher},
};

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::transport::protocol::{
    responses::CodexResponsesRequest, websocket::websocket_response_completed_id,
};

#[derive(Default)]
pub(super) struct WebSocketContinuationState {
    latest_response_id: Option<String>,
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
        input.extend(&items[..cut]);
        let reuse = self.history.is_some_and(|last| last.total == input);
        input.extend(&items[cut..]);
        if reuse && let Some(id) = self.latest_response_id.filter(|id| !id.is_empty()) {
            items.drain(..cut);
            request.set_previous_response_id(Some(id));
        }
        Self {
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
                        history.total.push(item);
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
                            history.total.extend(output);
                        }
                    } else if history.total.count - history.input.count < history.added {
                        self.history = None;
                    }
                }
                Some("response.incomplete") => self.history = None,
                _ => {}
            }
        }
        if let Some(id) = websocket_response_completed_id(value) {
            self.latest_response_id = Some(id);
        }
    }
}

struct HttpHistory {
    input: Prefix,
    total: Prefix,
    added: usize,
}

// 对齐 Codex 的历史项比较，保留工具结果及其调用绑定，只借用正文计算摘要
fn history_digest(previous: [u8; 32], item: &Value) -> [u8; 32] {
    let Some(fields) = item.as_object() else {
        return fingerprint((previous, 0_u8, item));
    };
    let kind = item["type"].as_str();
    let sampled = matches!(
        kind,
        Some("reasoning" | "function_call" | "custom_tool_call")
    ) || (kind == Some("message") && item["role"] == "assistant");
    let content: BTreeMap<_, _> = fields
        .iter()
        .filter(|(key, value)| match key.as_str() {
            "internal_chat_message_metadata_passthrough" => false,
            "metadata" if sampled => false,
            // Codex 回传空推理内容时可省略 content
            "content" if kind == Some("reasoning") => {
                !(value.is_null() || value.as_array().is_some_and(Vec::is_empty))
            }
            _ => true,
        })
        .collect();
    let results: Vec<_> = item["internal_chat_message_metadata_passthrough"]["executed_tool_calls"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .filter_map(|(index, call)| {
            Some((
                index,
                call.get("name"),
                call.get("arguments"),
                call.get("tool_result_metadata")?,
            ))
        })
        .collect();
    fingerprint((previous, 1_u8, content, results))
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Prefix {
    count: usize,
    digest: [u8; 32],
}

impl Prefix {
    fn extend(&mut self, items: &[Value]) {
        for item in items {
            self.push(item);
        }
    }

    fn push(&mut self, item: &Value) {
        self.digest = history_digest(self.digest, item);
        self.count += 1;
    }
}

// Value 的 Hash 忽略对象键顺序、保留数组顺序；摘要只在当前进程的连接租约内比较
fn fingerprint(value: impl Hash) -> [u8; 32] {
    struct DigestHasher(Sha256);

    impl Hasher for DigestHasher {
        fn write(&mut self, bytes: &[u8]) {
            self.0.update(bytes);
        }

        fn finish(&self) -> u64 {
            u64::from_be_bytes(self.0.clone().finalize().as_chunks::<8>().0[0])
        }
    }

    let mut hasher = DigestHasher(Sha256::new());
    value.hash(&mut hasher);
    hasher.0.finalize().into()
}
