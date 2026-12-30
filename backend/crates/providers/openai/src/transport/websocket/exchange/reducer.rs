//! WebSocket 事件归约与跨响应控制回执隔离

use gateway_core::diagnostics::TraceContext;
use gateway_protocol::openai::events;
use serde_json::Value;

use crate::transport::protocol::websocket::{
    websocket_event_type, websocket_metadata_headers, websocket_metadata_turn_state,
    websocket_response_is_interrupted,
};
use crate::transport::response_meta;

use super::super::continuation::WebSocketContinuationState;
use super::super::pool::CodexWebSocketConnectionMetadata;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::transport::websocket) enum WebSocketTerminalKind {
    Completed,
    Interrupted,
    Incomplete,
    Failed,
}

impl WebSocketTerminalKind {
    pub(in crate::transport::websocket) fn from_event(
        event: Option<&str>,
        value: &Value,
    ) -> Option<Self> {
        match event {
            Some("response.completed") => Some(Self::Completed),
            Some("response.incomplete") if websocket_response_is_interrupted(value) => {
                Some(Self::Interrupted)
            }
            Some("response.incomplete") => Some(Self::Incomplete),
            Some("response.failed" | "error") => Some(Self::Failed),
            _ => None,
        }
    }
}

pub(super) enum ExchangeAction {
    RateLimits(events::ParsedRateLimits),
    Forward {
        parsed: Option<Value>,
        terminal: Option<WebSocketTerminalKind>,
    },
    Ignore,
}

pub(super) struct ReducedWebSocketEvent {
    pub(super) action: ExchangeAction,
    pub(super) diagnostic_event_type: Option<String>,
    pub(super) turn_state_update: Option<String>,
}

pub(super) fn reduce_websocket_event(
    raw: &str,
    trace: &TraceContext,
    metadata: &mut CodexWebSocketConnectionMetadata,
    continuation: &mut WebSocketContinuationState,
) -> Option<ReducedWebSocketEvent> {
    // 未知或不可解析文本仍原样交付下游
    let parsed = serde_json::from_str::<Value>(raw).ok();
    trace.capture_parsed("upstream.event", raw.as_bytes(), parsed.as_ref());
    let Some(value) = parsed else {
        return Some(ReducedWebSocketEvent {
            action: ExchangeAction::Forward {
                parsed: None,
                terminal: None,
            },
            diagnostic_event_type: None,
            turn_state_update: None,
        });
    };
    let event = websocket_event_type(&value);
    // 中断回执可能晚于终态，只有明确属于该连接上一轮的回执才不计入本轮首帧和交付
    if matches!(
        event,
        Some("response.interrupt.accepted" | "response.interrupt.failed")
    ) && let Some(id) = continuation.latest_response_id()
        && !id.trim().is_empty()
        && value.get("response_id").and_then(Value::as_str) == Some(id)
    {
        return None;
    }
    let diagnostic_event_type = diagnostic_event_type(event);
    if let Some(parsed) = events::parse_rate_limits_event(&value) {
        let headers = events::rate_limits_to_header_pairs(&parsed);
        metadata.rate_limit_headers.extend(headers);
        return Some(ReducedWebSocketEvent {
            action: ExchangeAction::RateLimits(parsed),
            diagnostic_event_type,
            turn_state_update: None,
        });
    }

    response_meta::merge_response_metadata(
        &mut metadata.response_metadata,
        websocket_metadata_headers(&value),
    );
    let turn_state_update = websocket_metadata_turn_state(&value).and_then(|turn_state| {
        if metadata.turn_state.is_some() {
            return None;
        }
        metadata.turn_state = Some(turn_state.clone());
        Some(turn_state)
    });

    continuation.observe(event, &value);

    let terminal = WebSocketTerminalKind::from_event(event, &value);
    let action = if event == Some("codex.rate_limits") {
        ExchangeAction::Ignore
    } else {
        ExchangeAction::Forward {
            parsed: Some(value),
            terminal,
        }
    };
    Some(ReducedWebSocketEvent {
        action,
        diagnostic_event_type,
        turn_state_update,
    })
}

fn diagnostic_event_type(event_type: Option<&str>) -> Option<String> {
    const MAX_EVENT_TYPE_BYTES: usize = 128;

    let event_type = event_type?;
    (!event_type.is_empty()
        && event_type.len() <= MAX_EVENT_TYPE_BYTES
        && event_type.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'_' | b'-')
        }))
    .then(|| event_type.to_owned())
}
