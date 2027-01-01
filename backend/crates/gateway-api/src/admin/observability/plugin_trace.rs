//! 管理端请求详情只投影宿主记录的插件调用及同一请求的选号事实

use std::collections::HashMap;

use gateway_core::account::RotationStrategy;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[derive(Serialize)]
pub(super) struct PluginTraceView {
    entries: Vec<Entry>,
    truncated: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    sequence: u64,
    elapsed_ms: u64,
    attempt_index: u32,
    #[serde(flatten)]
    detail: Detail,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
enum Detail {
    Call(Call),
    Selection(Selection),
    Selected(Selected),
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Call {
    span_id: String,
    plugin_id: String,
    instance_id: String,
    version: String,
    generation: u64,
    stage: Stage,
    outcome: Outcome,
    duration_us: u64,
    queue_us: u64,
    callback_us: u64,
    next_us: u64,
    callbacks: u64,
    request_bytes: u64,
    response_bytes: u64,
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    policy: Option<Policy>,
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    stream: Option<Stream>,
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    middleware: Option<MiddlewareDecision>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Stage {
    Registration,
    Configuration,
    Authentication,
    Routing,
    Scheduling,
    Retry,
    Http,
    Service,
    Websocket,
    Request,
    Attempt,
    Outbound,
    Upstream,
    Observation,
    Management,
    CommandLine,
    PublicManagement,
    Maintenance,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Ok,
    Streaming,
    Cancelled,
    ProcessStart,
    Handshake,
    CallBudget,
    Protocol,
    InvalidResponse,
    Closed,
    Timeout,
    Capacity,
    Overloaded,
    Context,
    Remote,
}

#[derive(Deserialize, Serialize)]
struct Policy {
    decision: Decision,
    #[serde(skip_serializing_if = "Option::is_none")]
    excluded: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    delayed: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scored: Option<u64>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum MiddlewareDecision {
    PassThrough,
    Empty,
    MapStream,
    Respond,
    Prepared,
    Invalid,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Decision {
    Unhandled,
    Route,
    Reject,
    Pick,
    Delegate,
    Stop,
    Retry,
    Invalid,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Stream {
    outcome: Outcome,
    response_bytes: u64,
    duration_us: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Selection {
    strategy: RotationStrategy,
    candidate_count: u64,
    selected_account_id: Option<String>,
    #[serde(skip_deserializing)]
    smart_score: Option<f64>,
    #[serde(skip_deserializing)]
    preferred_result: Option<&'static str>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Selected {
    account_id: Option<String>,
    provider: String,
    transport: String,
    selection_ms: Option<u64>,
}

fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-+".contains(&b))
}

fn selection(data: &Value) -> Option<Selection> {
    let mut selection = Selection::deserialize(data).ok()?;
    if let Some(id) = &selection.selected_account_id {
        if !identifier(id) {
            return None;
        }
        selection.smart_score = data
            .get("candidates")
            .and_then(Value::as_array)
            .and_then(|items| items.iter().find(|item| item["accountId"] == *id))
            .and_then(|item| item["smartScore"].as_f64());
    }
    // 旧快照用 Debug 文本保存优先账号结果，只返回已知类别
    selection.preferred_result = match data.get("preferredResult").and_then(Value::as_str) {
        Some("Hit") => Some("hit"),
        Some("Missing") => Some("missing"),
        Some("OverriddenByPolicy") => Some("overridden_by_policy"),
        Some(
            "Blocked(OutsideClientScope)"
            | "Blocked(LocalAvailability)"
            | "Blocked(Excluded)"
            | "Blocked(ConcurrencyLimit)"
            | "Blocked(PolicyDelay)"
            | "Blocked(LowerWeight)",
        ) => Some("blocked"),
        _ => None,
    };
    Some(selection)
}

pub(super) fn project(trace: &Value) -> Option<PluginTraceView> {
    let events = trace.get("events")?.as_array()?;
    let mut decisions = HashMap::new();
    let mut streams = HashMap::new();
    // 同一实例可以并发执行多次，流终态与策略只按宿主调用 ID 关联
    for event in events {
        let data = &event["data"];
        let Some(id) = data.get("spanId").and_then(Value::as_str) else {
            continue;
        };
        match event["stage"].as_str() {
            Some("plugin.decision") => {
                decisions.insert(id, data);
            }
            Some("plugin.stream") => {
                streams.insert(id, data);
            }
            _ => {}
        }
    }

    let entries = events
        .iter()
        .filter_map(|event| {
            let data = &event["data"];
            let detail = match event["stage"].as_str()? {
                "plugin.call" => {
                    let mut call = Call::deserialize(data).ok()?;
                    Uuid::try_parse(&call.span_id).ok()?;
                    if !identifier(&call.plugin_id)
                        || !identifier(&call.instance_id)
                        || !identifier(&call.version)
                    {
                        return None;
                    }
                    if matches!(
                        call.stage,
                        Stage::Routing | Stage::Scheduling | Stage::Retry
                    ) {
                        call.policy = decisions
                            .get(call.span_id.as_str())
                            .and_then(|data| Policy::deserialize(*data).ok());
                    }
                    if matches!(
                        call.stage,
                        Stage::Request | Stage::Attempt | Stage::Outbound
                    ) {
                        call.middleware = decisions.get(call.span_id.as_str()).and_then(|data| {
                            MiddlewareDecision::deserialize(&data["decision"]).ok()
                        });
                    }
                    if matches!(call.outcome, Outcome::Streaming) {
                        call.stream = streams
                            .get(call.span_id.as_str())
                            .and_then(|data| Stream::deserialize(*data).ok())
                            .filter(|stream| !matches!(stream.outcome, Outcome::Streaming));
                    }
                    Detail::Call(call)
                }
                "account.selection" => Detail::Selection(selection(data)?),
                stage @ ("account.selected" | "upstream.selected") => {
                    let selected = Selected::deserialize(data).ok()?;
                    if selected.account_id.is_some() != (stage == "account.selected")
                        || selected
                            .account_id
                            .as_deref()
                            .is_some_and(|id| !identifier(id))
                        || !identifier(&selected.provider)
                        || !identifier(&selected.transport)
                    {
                        return None;
                    }
                    Detail::Selected(selected)
                }
                _ => return None,
            };
            Some(Entry {
                sequence: event["sequence"].as_u64()?,
                elapsed_ms: event["elapsedMs"].as_u64()?,
                attempt_index: u32::try_from(event["attemptIndex"].as_u64()?).ok()?,
                detail,
            })
        })
        .collect::<Vec<_>>();
    entries
        .iter()
        .any(|entry| matches!(entry.detail, Detail::Call(_)))
        .then(|| PluginTraceView {
            entries,
            truncated: trace["droppedEvents"].as_u64().is_some_and(|n| n > 0),
        })
}
