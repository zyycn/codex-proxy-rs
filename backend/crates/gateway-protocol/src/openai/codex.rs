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
    let previous = previous_reasoning_effort_override.map(Value::from);
    let reasoning_effort = reasoning_effort_override(body, previous.as_ref())
        .or_else(|| body.get("reasoning")?.get("effort"))
        .and_then(reasoning_effort_text);
    let parsed_turn_metadata = parsed_turn_metadata(body, turn_metadata);
    let turn_field = |key: &str| non_empty_string(parsed_turn_metadata.as_ref()?.get(key));
    let mut request_kind = turn_field("request_kind").map(ToOwned::to_owned);
    let subagent_kind = turn_field("subagent_kind").map(ToOwned::to_owned);
    // Codex 在轮次元数据中保留所选预设，正文强度可能已按模型转换或沿用续接基线
    let reasoning_preset = match (subagent_kind.as_ref(), turn_field("reasoning_effort")) {
        (None, Some("ultra")) => Some("ultra"),
        (None, Some("persistent")) => Some("persistent"),
        _ => None,
    };
    let compact_trigger = input_items(body)
        .iter()
        .any(|item| non_empty_string(item.get("type")) == Some("compaction_trigger"));
    let compact = request_kind.as_deref() == Some("compaction") || compact_trigger;
    // generate=false 才是预热，客户端分类提示不能把真实推理排除在用量统计外
    if body.get("generate").and_then(Value::as_bool) == Some(false) {
        request_kind = Some("prewarm".to_owned());
    } else if request_kind.as_deref() == Some("prewarm") {
        request_kind = None;
    }

    CodexResponsesRequestSemantics {
        reasoning_effort,
        request_kind,
        subagent_kind,
        reasoning_preset,
        compact,
    }
}

/// 配置更新不改变顶层基线，只有原生续接才继承上一响应的更新
/// 出站适配与续接保留原始值，避免把数字档位转成字符串
#[must_use]
pub fn reasoning_effort_override<'a>(
    body: &'a Map<String, Value>,
    previous: Option<&'a Value>,
) -> Option<&'a Value> {
    // 最后一条更新即使没有档位，也会结束之前的覆盖，恢复请求基线
    let update = input_items(body)
        .iter()
        .rev()
        .find(|item| item.get("type").and_then(Value::as_str) == Some("configuration_update"));
    let effort = match update {
        Some(item) => item.get("reasoning")?.get("effort")?,
        None => {
            non_empty_string(body.get("previous_response_id"))?;
            previous?
        }
    };
    (effort.is_u64() || non_empty_string(Some(effort)).is_some()).then_some(effort)
}

/// 请求观测统一用文本表示档位
#[must_use]
pub fn reasoning_effort_text(effort: &Value) -> Option<String> {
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
        || parsed_turn_metadata(body, turn_metadata)
            .as_ref()
            .and_then(|metadata| non_empty_string(metadata.get("subagent_kind")))
            .is_some_and(is_spawn)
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

fn input_items(body: &Map<String, Value>) -> &[Value] {
    body.get("input")
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn non_empty_string(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}
