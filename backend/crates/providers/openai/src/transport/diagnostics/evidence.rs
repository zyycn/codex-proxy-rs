//! 从已解析的 Responses 对象提取诊断计数和关联标识，不遍历正文内容

use std::collections::BTreeMap;

use gateway_core::diagnostics::{TraceContext, body_fingerprint};
use gateway_core::operation::GenerateRequest;
use gateway_protocol::openai::events::extract_usage;
use serde_json::{Map, Value, json};

use crate::transport::protocol::responses::CodexResponsesRequest;

pub(crate) fn record_input(trace: &TraceContext, request: &GenerateRequest) {
    if !trace.is_enabled() {
        return;
    }
    let body = request.protocol_payload().body();
    trace.record_evidence(
        "provider.request.input",
        json!({
            "transport": "provider_input",
            "tools": tool_count(body),
            "input": input_summary(body),
        }),
    );
}

pub(crate) fn record_outbound(
    trace: &TraceContext,
    stage: &'static str,
    body: &Map<String, Value>,
    transport: &'static str,
    headers: &reqwest::header::HeaderMap,
) {
    if !trace.is_enabled() {
        return;
    }
    let correlation = [
        "session_id", "thread_id", "x-codex-session-id", "x-codex-thread-id",
        "x-codex-window-id", "x-codex-turn-state", "x-codex-client-metadata",
    ].into_iter().map(|name| {
        let values = headers.get_all(name);
        (name.to_owned(), json!({
            "values": values.iter().take(4).map(|value| body_fingerprint(value.as_bytes())).collect::<Vec<_>>(),
            "omittedValues": values.iter().count().saturating_sub(4),
        }))
    }).collect::<Map<_, _>>();
    // 缓存键按 JSON 字符串编码，与已存重放记录使用同一比较口径
    let fields = match body.get("prompt_cache_key") {
        None => json!({"prompt_cache_key": null}),
        Some(key) => {
            identifier(key).map_or_else(|| json!({}), |id| json!({"prompt_cache_key": id}))
        }
    };
    trace.record_evidence(
        stage,
        json!({
            "transport": transport,
            "correlation": correlation,
            "fields": fields,
            "hasPreviousResponse": body.get("previous_response_id").is_some_and(Value::is_string),
            "tools": tool_count(body),
            "input": input_summary(body),
        }),
    );
}

fn tool_count(body: &Map<String, Value>) -> Option<usize> {
    body.get("tools").and_then(Value::as_array).map(Vec::len)
}

// 仅查看每项的类型和角色，增量出站时不补回已省略的历史
fn input_summary(body: &Map<String, Value>) -> Value {
    let items = body.get("input").and_then(Value::as_array);
    let mut messages = 0_usize;
    let mut reasoning_items = 0_usize;
    let mut first_reasoning_index = None;
    for (index, item) in items.into_iter().flatten().enumerate() {
        match item.get("type").and_then(Value::as_str) {
            Some("reasoning") => {
                reasoning_items += 1;
                first_reasoning_index.get_or_insert(index);
            }
            Some("message") => messages += 1,
            None if item.get("role").is_some() => messages += 1,
            _ => {}
        }
    }
    json!({
        "items": items.map(Vec::len),
        "messages": items.map(|_| messages),
        "reasoningItems": items.map(|_| reasoning_items),
        "firstReasoningIndex": first_reasoning_index,
    })
}

fn identifier(value: &Value) -> Option<Value> {
    let encoded = serde_json::to_vec(value.as_str()?).ok()?;
    Some(body_fingerprint(&encoded))
}

pub(crate) fn request_state(request: &CodexResponsesRequest) -> Value {
    let fingerprint = |value: Option<&str>| value.map(|value| body_fingerprint(value.as_bytes()));
    json!({
        "session": fingerprint(request.client_session_id.as_deref()),
        "clientConversation": fingerprint(request.client_conversation_id.as_deref()),
        "conversation": fingerprint(request.local_conversation_id.as_deref()),
        "window": fingerprint(request.codex_window_id.as_deref()),
        "turnState": fingerprint(request.turn_state.as_deref()),
        "metadataTurnState": request.client_metadata().and_then(|metadata| metadata.get("x-codex-turn-state")).and_then(identifier),
        "previousResponse": fingerprint(request.previous_response_id()),
        "promptCacheKey": request.body().get("prompt_cache_key").and_then(identifier),
    })
}

pub(crate) fn record_parse_gap(
    trace: &TraceContext,
    reason: &'static str,
    body: Option<&[u8]>,
    event_type: Option<&str>,
) {
    if trace.is_enabled() {
        trace.record_evidence(
            "provider.response.parse_gap",
            json!({
                "reason": reason,
                "body": body.map(body_fingerprint),
                "eventType": event_type.map(|kind| body_fingerprint(kind.as_bytes())),
            }),
        );
    }
}

pub(crate) fn record_response_usage(trace: &TraceContext, event_type: &str, value: &Value) {
    if !trace.is_enabled() {
        return;
    }
    let response = value.get("response").unwrap_or(value);
    let usage = response.get("usage");
    let source = usage.unwrap_or(response);
    let parsed = extract_usage(response);
    trace.record_evidence("provider.response.usage", json!({
        "eventType": event_type,
        "responseId": response.get("id").and_then(identifier),
        "boundary": "terminal_event_observed",
        "inputTransformations": input_transformations(value.pointer("/response/input_transformations")),
        "usageState": match usage { None => "missing", Some(Value::Object(_)) => "object", Some(_) => "invalid" },
        "fields": {
            "inputTokens": token_field(source, &["/input_tokens", "/prompt_tokens"]),
            "outputTokens": token_field(source, &["/output_tokens", "/completion_tokens"]),
            "cachedInputTokens": token_field(source, &["/input_tokens_details/cached_tokens", "/prompt_tokens_details/cached_tokens", "/cached_tokens"]),
            "cacheWriteInputTokens": token_field(source, &["/input_tokens_details/cache_write_tokens", "/prompt_tokens_details/cache_write_tokens", "/cache_write_tokens"]),
            "reasoningOutputTokens": token_field(source, &["/output_tokens_details/reasoning_tokens", "/completion_tokens_details/reasoning_tokens", "/reasoning_tokens"]),
            "totalTokens": token_field(source, &["/total_tokens"]),
        },
        "parsedUsage": parsed,
    }));
}

fn input_transformations(value: Option<&Value>) -> Value {
    const KNOWN_REASONS: &[&str] = &[
        "organization_mismatch",
        "end_user_mismatch",
        "model_mismatch",
        "prefix_mismatch",
        "turn_boundary",
    ];
    let items = match value {
        None => return json!({"state": "missing"}),
        Some(Value::Array(items)) => items,
        Some(_) => return json!({"state": "invalid"}),
    };
    let mut by_reason = BTreeMap::new();
    for item in items {
        if item.get("type").and_then(Value::as_str) != Some("reasoning")
            || item.get("action").and_then(Value::as_str) != Some("removed")
        {
            continue;
        }
        // 仅允许已知原因作为诊断键，避免保存上游自定义内容
        let reason = item
            .get("reason")
            .and_then(Value::as_str)
            .filter(|reason| KNOWN_REASONS.contains(reason))
            .unwrap_or("other");
        *by_reason.entry(reason).or_insert(0_usize) += 1;
    }
    json!({
        "state": if items.is_empty() { "empty" } else { "non_empty" },
        "reasoningRemoved": by_reason.values().sum::<usize>(),
        "byReason": by_reason,
    })
}

fn token_field(source: &Value, paths: &[&str]) -> Value {
    // 各已知位置分别记录存在性与数值；取舍仍由共享 usage parser 决定
    Value::Array(
        paths
            .iter()
            .map(|path| match source.pointer(path) {
                Some(value) => match value.as_u64() {
                    Some(value) => json!({"state": "value", "source": path, "value": value}),
                    None => json!({"state": "invalid", "source": path}),
                },
                None => json!({"state": "missing", "source": path}),
            })
            .collect(),
    )
}
