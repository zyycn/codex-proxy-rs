//! 物理 WS 的响应归属与 HTTP 全量输入的增量续接

use std::hash::Hash;

use gateway_protocol::request::StringDigests;
use serde_json::Value;

use crate::transport::protocol::{
    responses::{CodexResponsesRequest, HistoryProtocol},
    websocket::websocket_response_completed_id,
};

use super::history::{ChatItem, HistoryItem, fingerprint};

#[derive(Default)]
pub(super) struct WebSocketContinuationState {
    latest_response_id: Option<String>,
    history: Option<HttpHistory>,
}

impl WebSocketContinuationState {
    pub(super) fn delegated(response_id: String) -> Self {
        Self {
            latest_response_id: Some(response_id),
            history: None,
        }
    }

    pub(super) fn clear_http_history(&mut self) {
        self.history = None;
    }

    pub(super) fn latest_response_id(&self) -> Option<&str> {
        self.latest_response_id.as_deref()
    }

    pub(super) fn http_history(&self) -> Option<HttpHistory> {
        self.history
    }

    pub(super) fn begin_http_request(
        self,
        request: &mut CodexResponsesRequest,
        prefix: &mut Option<Vec<Value>>,
    ) -> Self {
        let Some(mut input) = Prefix::start(request) else {
            return Self::default();
        };
        let protocol = request.history_protocol;
        let strings = request.string_digests.upgrade();
        let strings = strings.as_deref();
        let Some(Value::Array(items)) = request.body_mut().get_mut("input") else {
            return Self::default();
        };
        let cut = self
            .history
            .as_ref()
            .map_or(0, |last| last.total.count.min(items.len()));
        input.extend_input(&items[..cut], protocol, strings);
        let reuse = self
            .history
            .is_some_and(|last| last.total == input || last.replay.matches(input, items));
        input.extend_input(&items[cut..], protocol, strings);
        if reuse && let Some(id) = self.latest_response_id.filter(|id| !id.is_empty()) {
            // WS 只发送尾部，前缀交还给本次请求以备 HTTP 回退
            let tail = items.split_off(cut);
            *prefix = Some(std::mem::replace(items, tail));
            request.set_previous_response_id(Some(id));
        }
        Self {
            latest_response_id: None,
            history: Some(HttpHistory {
                input,
                total: input,
                replay: ReasoningReplay::Unseen,
                added: 0,
                protocol,
            }),
        }
    }

    pub(super) fn observe(&mut self, event: Option<&str>, value: &Value) {
        if let Some(history) = &mut self.history
            && history.observe(event, value).is_none()
        {
            self.history = None;
        }
        if matches!(event, Some("response.completed" | "response.incomplete")) {
            self.latest_response_id = websocket_response_completed_id(value);
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct HttpHistory {
    input: Prefix,
    total: Prefix,
    replay: ReasoningReplay,
    added: usize,
    protocol: HistoryProtocol,
}

// 仅为上轮唯一的加密推理项保留一个省略 ID 的备用前缀，不保存原始 ID 或正文
#[derive(Clone, Copy)]
enum ReasoningReplay {
    Unseen,
    ExactOnly,
    WithoutId {
        total: Prefix,
        index: usize,
        id_digest: [u8; 32],
    },
}

impl ReasoningReplay {
    fn observe(&mut self, prefix: Prefix, item: &Value) {
        if item["type"] != "reasoning" {
            if let Self::WithoutId { total, .. } = self {
                total.push(HistoryItem::Output(item), None);
            }
            return;
        }
        // 多个推理项不尝试组合不同的 ID 省略方式
        *self = if matches!(self, Self::Unseen)
            && let Some(id) = item["id"].as_str()
            && id.strip_prefix("rs_").is_some_and(|s| !s.trim().is_empty())
            && item["encrypted_content"]
                .as_str()
                .is_some_and(|s| !s.trim().is_empty())
        {
            let mut total = prefix;
            total.push(HistoryItem::OutputWithoutReasoningId(item), None);
            Self::WithoutId {
                total,
                index: prefix.count,
                id_digest: fingerprint(id, None),
            }
        } else {
            Self::ExactOnly
        };
    }

    fn matches(&self, input: Prefix, items: &[Value]) -> bool {
        let Self::WithoutId {
            total,
            index,
            id_digest,
        } = self
        else {
            return false;
        };
        // 摘要投影中 null 与缺省相同，兼容路径只接受缺省，且不能有对旧 ID 的引用
        *total == input
            && items[*index].get("id").is_none()
            && !items
                .iter()
                .filter_map(|item| item["id"].as_str())
                .any(|id| id.starts_with("rs_") && fingerprint(id, None) == *id_digest)
    }
}

impl HttpHistory {
    fn observe(&mut self, event: Option<&str>, value: &Value) -> Option<()> {
        let observed = self.total.count - self.input.count;
        match event {
            Some("response.output_item.added") => self.added += 1,
            Some("response.output_item.done") => {
                if value["output_index"].as_u64()? != observed as u64 {
                    return None;
                }
                self.push_output(value.get("item").filter(|i| i.is_object())?)?;
            }
            Some("response.completed") => {
                // 完整终态优先，省略输出的终态只采用连续完成的流式项
                if let Some(output) = value.pointer("/response/output").and_then(Value::as_array)
                    && !output.is_empty()
                {
                    if output.len() < self.added.max(observed) {
                        return None;
                    }
                    self.total = self.input;
                    self.replay = ReasoningReplay::Unseen;
                    for item in output {
                        self.push_output(item)?;
                    }
                } else if observed < self.added
                    || (self.protocol == HistoryProtocol::Chat && observed == 0)
                {
                    return None;
                }
            }
            Some("response.incomplete") => return None,
            _ => {}
        }
        Some(())
    }

    fn push_output(&mut self, item: &Value) -> Option<()> {
        match self.protocol {
            HistoryProtocol::Responses => {
                self.replay.observe(self.total, item);
                self.total.push(HistoryItem::Output(item), None);
            }
            HistoryProtocol::Chat => {
                if self.total.count != self.input.count {
                    return None;
                }
                self.total.push(ChatItem::replay(item)?, None);
            }
        }
        Some(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Prefix {
    count: usize,
    digest: [u8; 32],
}

impl Prefix {
    pub(super) fn can_route(request: &CodexResponsesRequest) -> bool {
        Self::owner(request).is_some()
            && request
                .body()
                .get("input")
                .and_then(Value::as_array)
                .is_some_and(|items| !items.is_empty())
    }

    fn owner(request: &CodexResponsesRequest) -> Option<&str> {
        if request.store()
            || !request.generate()
            || request.body().contains_key("previous_response_id")
        {
            return None;
        }
        request.client_api_key_id.as_deref()
    }

    fn start(request: &CodexResponsesRequest) -> Option<Self> {
        let owner = Self::owner(request)?;
        let body = request.body();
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
        let strings = request.string_digests.upgrade();
        Some(Self {
            count: 0,
            digest: fingerprint(
                (owner, request.history_protocol, properties),
                strings.as_deref(),
            ),
        })
    }

    // 仅在多条空闲连接间选路时比较前缀，锁外按长度递增扫描一次
    // 选路结果不授权增量发送，取得独占租约后仍须匹配实际连接的完整历史
    pub(super) fn preferred_lane(
        request: &CodexResponsesRequest,
        lanes: impl Iterator<Item = (u8, HttpHistory)>,
    ) -> Option<u8> {
        let mut lanes = lanes.peekable();
        let first = lanes.next()?;
        if lanes.peek().is_none() {
            return Some(first.0);
        }
        let mut candidates = std::iter::once(first)
            .chain(lanes)
            .flat_map(|(lane, history)| {
                [
                    (history.input, lane, None),
                    (history.total, lane, Some(history.replay)),
                ]
            })
            .collect::<Vec<_>>();
        let items = request.body().get("input")?.as_array()?;
        let mut prefix = Self::start(request)?;
        let strings = request.string_digests.upgrade();
        // 同长度先选完整匹配，再选仅省略推理 ID 的回传，最后才是仅输入匹配
        candidates.sort_unstable_by_key(|(p, _, _)| p.count);
        let mut best = None;
        for (old, lane, replay) in candidates {
            if old.count > items.len() {
                break;
            }
            prefix.extend_input(
                &items[prefix.count..old.count],
                request.history_protocol,
                strings.as_deref(),
            );
            let rank = match replay {
                Some(_) if old == prefix => 2,
                Some(replay) if replay.matches(prefix, items) => 1,
                None if old == prefix => 0,
                _ => continue,
            };
            if best.is_none_or(|(count, priority, _)| (old.count, rank) > (count, priority)) {
                best = Some((old.count, rank, lane));
            }
        }
        best.map(|(_, _, lane)| lane)
    }

    fn extend_input(
        &mut self,
        items: &[Value],
        protocol: HistoryProtocol,
        strings: Option<&StringDigests>,
    ) {
        for item in items {
            if protocol == HistoryProtocol::Chat {
                // 用户消息、工具结果等原样比较，保留缓存断点等扩展字段
                self.push(
                    ChatItem::replay(item).unwrap_or(ChatItem::Input(item)),
                    strings,
                );
            } else {
                self.push(HistoryItem::Input(item), strings);
            }
        }
    }

    fn push(&mut self, item: impl Hash, strings: Option<&StringDigests>) {
        self.digest = fingerprint((self.digest, item), strings);
        self.count += 1;
    }
}
