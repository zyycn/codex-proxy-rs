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
    defer_failed_continuation: bool,
    history: Option<HttpHistory>,
}

impl WebSocketContinuationState {
    pub(super) fn delegated(response_id: String) -> Self {
        Self {
            latest_response_id: Some(response_id),
            ..Self::default()
        }
    }

    pub(super) fn begin_websocket_request(&mut self, defer_failed_continuation: bool) {
        // 迟到的控制回执仍需按上一轮 ID 识别，保留 ID 本身不授权失败后复用连接
        self.history = None;
        self.defer_failed_continuation =
            defer_failed_continuation && self.latest_response_id.is_some();
    }

    pub(super) fn defer_failed_continuation(&self) -> bool {
        self.defer_failed_continuation
    }

    pub(super) fn latest_response_id(&self) -> Option<&str> {
        self.latest_response_id.as_deref()
    }

    pub(super) fn http_prefixes(&self) -> Option<[Prefix; 2]> {
        let history = self.history.as_ref()?;
        Some([history.input, history.total])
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
        let reuse = self.history.is_some_and(|last| last.total == input);
        input.extend_input(&items[cut..], protocol, strings);
        if reuse && let Some(id) = self.latest_response_id.filter(|id| !id.is_empty()) {
            // WS 只发送尾部，前缀交还给本次请求以备 HTTP 回退
            let tail = items.split_off(cut);
            *prefix = Some(std::mem::replace(items, tail));
            request.set_previous_response_id(Some(id));
        }
        Self {
            history: Some(HttpHistory {
                input,
                total: input,
                added: 0,
                protocol,
            }),
            ..Self::default()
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

struct HttpHistory {
    input: Prefix,
    total: Prefix,
    added: usize,
    protocol: HistoryProtocol,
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
            HistoryProtocol::Responses => self.total.push(HistoryItem::Output(item), None),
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
        lanes: impl Iterator<Item = (u8, [Self; 2])>,
    ) -> Option<u8> {
        let mut lanes = lanes.peekable();
        let first = lanes.next()?;
        if lanes.peek().is_none() {
            return Some(first.0);
        }
        let mut candidates = std::iter::once(first)
            .chain(lanes)
            .flat_map(|(lane, [input, total])| [(input, lane, false), (total, lane, true)])
            .collect::<Vec<_>>();
        let items = request.body().get("input")?.as_array()?;
        let mut prefix = Self::start(request)?;
        let strings = request.string_digests.upgrade();
        // 同长度优先选中包含上轮输出的完整匹配
        candidates.sort_unstable_by_key(|(p, _, complete)| (p.count, *complete));
        let mut best = None;
        for (old, lane, _) in candidates {
            if old.count > items.len() {
                break;
            }
            prefix.extend_input(
                &items[prefix.count..old.count],
                request.history_protocol,
                strings.as_deref(),
            );
            if old == prefix {
                best = Some(lane);
            }
        }
        best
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
