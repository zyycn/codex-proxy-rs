//! 解析 Codex 请求的会话身份、轮次元数据与推理预设

use serde_json::{Map, Value};

/// 标记实际入站的 Responses WS 帧，独立于出站传输偏好
pub const WEBSOCKET_FRAME_CONTEXT_KEY: &str = "websocket_frame";

/// 当前帧携带的完整元数据仅用于解释正文，握手或 HTTP 头保留各自的出站值
#[must_use]
pub fn observed_turn_metadata<'a>(
    body: &'a Map<String, Value>,
    header: Option<&'a str>,
    websocket_frame: bool,
) -> Option<&'a str> {
    if websocket_frame && let Some(frame) = client_metadata_string(body, "x-codex-turn-metadata") {
        return Some(frame);
    }
    header
}

/// HTTP 请求使用本次请求头，WS 帧使用本次正文或首次握手头
#[must_use]
pub fn context_turn_metadata<'a>(
    body: &'a Map<String, Value>,
    context: &'a Map<String, Value>,
) -> Option<&'a str> {
    observed_turn_metadata(
        body,
        context.get("turn_metadata").and_then(Value::as_str),
        context
            .get(WEBSOCKET_FRAME_CONTEXT_KEY)
            .and_then(Value::as_bool)
            == Some(true),
    )
}

/// 各 Codex 端点共用的显式根会话身份
/// 连接边界的 session_id 优先，
/// 正文及官方 metadata 只做回退；不从 turn、window 或请求内容猜测归属
#[must_use]
pub fn codex_session_id(body: &Map<String, Value>, context: &Map<String, Value>) -> Option<String> {
    codex_identity_field(body, context, "session_id")
}

/// 账号绑定使用逻辑会话身份；Responses 的 session-id 可能只是缓存路由键
/// WebSocket 每帧元数据优先于连接上下文，缺少逻辑元数据时才回退到显式 session_id
#[must_use]
pub fn codex_account_session_id(
    body: &Map<String, Value>,
    context: &Map<String, Value>,
) -> Option<String> {
    client_metadata_string(body, "session_id")
        .map(str::to_owned)
        .or_else(|| request_turn_metadata(body).and_then(turn_metadata_session_id))
        .or_else(|| context_turn_metadata(body, context).and_then(turn_metadata_session_id))
        .or_else(|| non_empty_string(body.get("session_id")).map(str::to_owned))
        .or_else(|| codex_session_id(body, context))
}

/// 每条请求的逻辑线程身份，与缓存路由头分开解析
#[must_use]
pub fn codex_account_thread_id(
    body: &Map<String, Value>,
    context: &Map<String, Value>,
) -> Option<String> {
    client_metadata_string(body, "thread_id")
        .map(str::to_owned)
        .or_else(|| request_turn_metadata(body).and_then(turn_metadata_thread_id))
        .or_else(|| context_turn_metadata(body, context).and_then(turn_metadata_thread_id))
        .or_else(|| codex_thread_id(body, context))
}

#[must_use]
pub fn turn_metadata_thread_id(metadata: &str) -> Option<String> {
    let metadata: Value = serde_json::from_str(metadata).ok()?;
    non_empty_string(metadata.get("thread_id")).map(str::to_owned)
}

#[must_use]
pub fn turn_metadata_session_id(metadata: &str) -> Option<String> {
    let metadata: Value = serde_json::from_str(metadata).ok()?;
    non_empty_string(metadata.get("session_id")).map(str::to_owned)
}

/// 官方工具调用的 turn_id，同时用于关联独立 Images 请求
#[must_use]
pub fn codex_turn_id(body: &Map<String, Value>, context: &Map<String, Value>) -> Option<String> {
    client_metadata_string(body, "turn_id")
        .map(str::to_owned)
        .or_else(|| request_turn_metadata(body).and_then(turn_metadata_turn_id))
        .or_else(|| context_turn_metadata(body, context).and_then(turn_metadata_turn_id))
        .or_else(|| codex_identity_field(body, context, "turn_id"))
}

#[must_use]
pub fn turn_metadata_turn_id(metadata: &str) -> Option<String> {
    let metadata: Value = serde_json::from_str(metadata).ok()?;
    non_empty_string(metadata.get("turn_id")).map(str::to_owned)
}

/// 各 Codex 端点共用的显式线程身份，与根会话采用相同的来源优先级
#[must_use]
pub fn codex_thread_id(body: &Map<String, Value>, context: &Map<String, Value>) -> Option<String> {
    codex_identity_field(body, context, "thread_id")
}

fn codex_identity_field(
    body: &Map<String, Value>,
    context: &Map<String, Value>,
    field: &str,
) -> Option<String> {
    non_empty_string(context.get(field))
        .or_else(|| non_empty_string(body.get(field)))
        .or_else(|| client_metadata_string(body, field))
        .map(str::to_owned)
        .or_else(|| {
            let metadata = context_turn_metadata(body, context)
                .filter(|value| !value.trim().is_empty())
                .or_else(|| request_turn_metadata(body))?;
            let metadata: Value = serde_json::from_str(metadata).ok()?;
            non_empty_string(metadata.get(field)).map(str::to_owned)
        })
        .or_else(|| {
            body.get("context")
                .and_then(|context| non_empty_string(context.get(field)))
                .map(str::to_owned)
        })
}

/// 从 OpenAI Responses 请求中提取的稳定 Codex 请求语义
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodexResponsesRequestSemantics {
    /// 按最新配置更新与请求基线解析的推理强度
    pub reasoning_effort: Option<String>,
    /// 对话内持续生效的推理强度更新，供原生续接继承
    pub reasoning_effort_override: Option<String>,
    /// Codex turn metadata 中的请求类型
    pub request_kind: Option<String>,
    /// Codex turn metadata 中的子代理类型
    pub subagent_kind: Option<String>,
    /// 主线程选用的推理预设，独立于实际请求强度
    pub reasoning_preset: Option<&'static str>,
    /// 请求是否为 Codex 压缩请求
    pub compact: bool,
}

/// 从 Responses body 与非 wire 协议上下文中提取 Codex 语义
#[must_use]
pub fn codex_responses_request_semantics(
    body: &Map<String, Value>,
    context: &Map<String, Value>,
) -> CodexResponsesRequestSemantics {
    codex_responses_request_semantics_with_turn_metadata(
        body,
        context_turn_metadata(body, context),
        None,
    )
}

/// 结合权威 turn metadata 与原生续接配置，从 Responses body 中提取 Codex 语义
#[must_use]
pub fn codex_responses_request_semantics_with_turn_metadata(
    body: &Map<String, Value>,
    turn_metadata: Option<&str>,
    previous_reasoning_effort_override: Option<&str>,
) -> CodexResponsesRequestSemantics {
    let metadata = parsed_turn_metadata(body, turn_metadata);
    let kind = request_kind(metadata.as_ref());
    // 最后的空配置也会重置历史更新，元数据已声明压缩时只需找到这条配置
    let mut configuration = None;
    let mut compact = kind == Some("compaction");
    for (item_type, item) in reversed_input_items(body) {
        if configuration.is_none() && item_type == "configuration_update" {
            configuration = Some(item);
        } else if !compact && is_compaction_trigger(item_type) {
            compact = true;
        }
        if compact && configuration.is_some() {
            break;
        }
    }
    // 配置更新不改变顶层基线，只有 previous_response_id 续接才继承上一响应的更新
    let reasoning_effort_override = configuration
        .map(|item| reasoning_effort(item.get("reasoning")))
        .unwrap_or_else(|| {
            previous_reasoning_effort_override
                .filter(|_| non_empty_string(body.get("previous_response_id")).is_some())
                .map(ToOwned::to_owned)
        });
    let reasoning_effort = reasoning_effort_override
        .clone()
        .or_else(|| reasoning_effort(body.get("reasoning")));
    let subagent_kind = subagent_kind(metadata.as_ref()).map(ToOwned::to_owned);
    // Codex 在轮次元数据中保留所选预设，正文强度可能已按模型转换或沿用续接基线
    let preset = metadata
        .as_ref()
        .and_then(|value| non_empty_string(value.get("reasoning_effort")));
    let reasoning_preset = match (subagent_kind.as_ref(), preset) {
        (None, Some("ultra")) => Some("ultra"),
        (None, Some("persistent")) => Some("persistent"),
        _ => None,
    };
    // generate=false 才是预热，客户端分类提示不能把真实推理排除在用量统计外
    let request_kind = if is_prewarm(body) {
        Some("prewarm")
    } else {
        kind.filter(|kind| *kind != "prewarm")
    };

    CodexResponsesRequestSemantics {
        reasoning_effort,
        reasoning_effort_override,
        request_kind: request_kind.map(ToOwned::to_owned),
        subagent_kind,
        reasoning_preset,
        compact,
    }
}

fn request_kind(metadata: Option<&Value>) -> Option<&str> {
    non_empty_string(metadata?.get("request_kind"))
}

fn is_prewarm(body: &Map<String, Value>) -> bool {
    body.get("generate").and_then(Value::as_bool) == Some(false)
}

/// 返回入口会话 ID 与可关联的线程、轮次 ID，预热不绑定身份，压缩只保留会话
#[must_use]
pub fn client_request_ids(
    body: &Map<String, Value>,
    context: &Map<String, Value>,
) -> (Option<String>, Option<(String, String)>) {
    if is_prewarm(body) {
        return (None, None);
    }
    (
        codex_account_session_id(body, context),
        client_turn_ids(body, context),
    )
}

fn client_turn_ids(
    body: &Map<String, Value>,
    context: &Map<String, Value>,
) -> Option<(String, String)> {
    let metadata = parsed_turn_metadata(body, context_turn_metadata(body, context));
    if request_kind(metadata.as_ref()) != Some("turn") {
        return None;
    }
    // 只有可关联的正式轮次需要检查历史压缩标记，无需读取推理配置
    let ids = (
        codex_account_thread_id(body, context)?,
        codex_turn_id(body, context)?,
    );
    let compact = reversed_input_items(body).any(|(kind, _)| is_compaction_trigger(kind));
    (!compact).then_some(ids)
}

fn reasoning_effort(reasoning: Option<&Value>) -> Option<String> {
    let effort = reasoning?.get("effort")?;
    non_empty_string(Some(effort))
        .map(ToOwned::to_owned)
        .or_else(|| effort.as_u64().map(|value| value.to_string()))
}

/// 只识别协作线程自己的生成请求，review、compact、guardian 和父线程的工具历史均不受限
#[must_use]
pub fn collaboration_subagent_requested<'a>(
    body: &Map<String, Value>,
    context: &Map<String, Value>,
    header: impl Fn(&str) -> Option<&'a str>,
) -> bool {
    let is_spawn = |kind: &str| matches!(kind.trim(), "thread_spawn" | "collab_spawn");
    let subagent =
        header("x-openai-subagent").or_else(|| non_empty_string(context.get("subagent")));
    let turn_metadata =
        header("x-codex-turn-metadata").or_else(|| context_turn_metadata(body, context));
    subagent.is_some_and(is_spawn)
        || client_metadata_string(body, "x-openai-subagent").is_some_and(is_spawn)
        || turn_subagent_kind(body, turn_metadata)
            .as_deref()
            .is_some_and(is_spawn)
}

/// 身份与传输只需轮次元数据，无需遍历历史中的配置更新与压缩请求
#[must_use]
pub fn turn_subagent_kind(
    body: &Map<String, Value>,
    turn_metadata: Option<&str>,
) -> Option<String> {
    subagent_kind(parsed_turn_metadata(body, turn_metadata).as_ref()).map(ToOwned::to_owned)
}

fn subagent_kind(metadata: Option<&Value>) -> Option<&str> {
    non_empty_string(metadata?.get("subagent_kind"))
}

fn parsed_turn_metadata(body: &Map<String, Value>, turn_metadata: Option<&str>) -> Option<Value> {
    // 权威上下文与显式 turnMetadata 即使为空也不退回其他别名
    turn_metadata
        .or_else(|| body.get("turnMetadata").and_then(Value::as_str))
        .or_else(|| request_turn_metadata(body))
        .and_then(|value| serde_json::from_str(value).ok())
}

fn request_turn_metadata(body: &Map<String, Value>) -> Option<&str> {
    non_empty_string(body.get("turnMetadata"))
        .or_else(|| non_empty_string(body.get("turn_metadata")))
        .or_else(|| non_empty_string(body.get("x-codex-turn-metadata")))
        .or_else(|| client_metadata_string(body, "x-codex-turn-metadata"))
        .or_else(|| client_metadata_string(body, "turnMetadata"))
        .or_else(|| client_metadata_string(body, "turn_metadata"))
}

fn client_metadata_string<'a>(body: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    body.get("client_metadata")
        .and_then(Value::as_object)
        .and_then(|metadata| non_empty_string(metadata.get(key)))
}

fn reversed_input_items(body: &Map<String, Value>) -> impl Iterator<Item = (&str, &Value)> {
    body.get("input")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .rev()
        .filter_map(|item| Some((item.get("type")?.as_str()?, item)))
}

fn is_compaction_trigger(kind: &str) -> bool {
    kind.trim() == "compaction_trigger"
}

fn non_empty_string(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}
