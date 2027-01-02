//! 管理端请求详情只投影宿主记录的插件调用及同一请求的选号事实

use gateway_core::account::RotationStrategy;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Serialize)]
pub(super) struct PluginTraceView {
    entries: Vec<Entry>,
    truncated: bool,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = PluginTraceEntry))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    sequence: u64,
    elapsed_ms: u64,
    attempt_index: u32,
    #[serde(flatten)]
    detail: Detail,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = PluginTraceDetail))]
#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
enum Detail {
    Call(Call),
    Selection(Selection),
    Selected(Selected),
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = PluginTraceCallFacts))]
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct CallFacts {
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
}

// 分阶段数据只从经过校验的 phases 投影，不从原始调用记录反序列化
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = PluginTraceCall))]
#[derive(Serialize)]
struct Call {
    #[serde(flatten)]
    facts: CallFacts,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(nullable = false))]
    policy: Option<Policy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(nullable = false))]
    stream: Option<Stream>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(nullable = false))]
    middleware: Option<MiddlewareDecision>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = PluginTraceStage))]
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

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = PluginTraceOutcome))]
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

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = PluginTracePolicy))]
#[derive(Deserialize, Serialize)]
struct Policy {
    decision: Decision,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(nullable = false))]
    excluded: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(nullable = false))]
    delayed: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(nullable = false))]
    scored: Option<u64>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = PluginTraceMiddlewareDecision))]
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

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = PluginTraceDecision))]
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

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = PluginTraceStream))]
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Stream {
    outcome: Outcome,
    response_bytes: u64,
    duration_us: u64,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = PluginTraceSelectionFacts))]
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct SelectionFacts {
    strategy: RotationStrategy,
    candidate_count: u64,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    selected_account_id: Option<String>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = PluginTraceSelection))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Selection {
    #[serde(flatten)]
    facts: SelectionFacts,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    smart_score: Option<f64>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    preferred_result: Option<PreferredResult>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = PluginTracePreferredResult))]
#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum PreferredResult {
    Hit,
    Missing,
    OverriddenByPolicy,
    Blocked,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = PluginTraceSelected))]
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Selected {
    #[cfg_attr(feature = "openapi", schema(required = true))]
    account_id: Option<String>,
    provider: String,
    transport: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    selection_ms: Option<u64>,
}

fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-+".contains(&b))
}

fn selection(data: &Value) -> Option<Selection> {
    let facts = SelectionFacts::deserialize(data).ok()?;
    let mut smart_score = None;
    if let Some(id) = &facts.selected_account_id {
        if !identifier(id) {
            return None;
        }
        smart_score = data
            .get("candidates")
            .and_then(Value::as_array)
            .and_then(|items| items.iter().find(|item| item["accountId"] == *id))
            .and_then(|item| item["smartScore"].as_f64());
    }
    // 旧快照用 Debug 文本保存优先账号结果，只返回已知类别
    let preferred_result = match data.get("preferredResult").and_then(Value::as_str) {
        Some("Hit") => Some(PreferredResult::Hit),
        Some("Missing") => Some(PreferredResult::Missing),
        Some("OverriddenByPolicy") => Some(PreferredResult::OverriddenByPolicy),
        Some(
            "Blocked(OutsideClientScope)"
            | "Blocked(LocalAvailability)"
            | "Blocked(Excluded)"
            | "Blocked(ConcurrencyLimit)"
            | "Blocked(PolicyDelay)"
            | "Blocked(LowerWeight)",
        ) => Some(PreferredResult::Blocked),
        _ => None,
    };
    Some(Selection {
        facts,
        smart_score,
        preferred_result,
    })
}

pub(super) fn project(trace: &Value) -> Option<PluginTraceView> {
    let events = trace.get("events")?.as_array()?;
    let entries = events
        .iter()
        .filter_map(|event| {
            let data = &event["data"];
            let detail = match event["stage"].as_str()? {
                "plugin.call" => {
                    let facts = CallFacts::deserialize(data).ok()?;
                    Uuid::try_parse(&facts.span_id).ok()?;
                    if !identifier(&facts.plugin_id)
                        || !identifier(&facts.instance_id)
                        || !identifier(&facts.version)
                    {
                        return None;
                    }
                    let mut call = Call {
                        facts,
                        policy: None,
                        stream: None,
                        middleware: None,
                    };
                    for phase in event["phases"].as_array().into_iter().flatten() {
                        let facts = &phase["data"];
                        match phase["stage"].as_str() {
                            Some("plugin.decision") => match call.facts.stage {
                                Stage::Routing | Stage::Scheduling | Stage::Retry => {
                                    call.policy = Policy::deserialize(facts).ok();
                                }
                                Stage::Request | Stage::Attempt | Stage::Outbound => {
                                    call.middleware =
                                        MiddlewareDecision::deserialize(&facts["decision"]).ok();
                                }
                                _ => {}
                            },
                            Some("plugin.stream")
                                if matches!(call.facts.outcome, Outcome::Streaming) =>
                            {
                                call.stream = Stream::deserialize(facts)
                                    .ok()
                                    .filter(|stream| !matches!(stream.outcome, Outcome::Streaming));
                            }
                            _ => {}
                        }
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
