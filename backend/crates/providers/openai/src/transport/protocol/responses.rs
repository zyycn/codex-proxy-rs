//! Codex Responses 请求、传输要求、事件信号与流式错误的协议解析

use std::{fmt, time::Duration};

use gateway_core::account::FastMode;
use gateway_core::engine::middleware::MiddlewareHeader;
use gateway_protocol::openai::{
    CODEX_AUTO_REVIEW_MODEL, CodexGuardianRole,
    CodexResponsesRequestSemantics as CodexRequestSemantics,
    codex_responses_request_semantics_with_turn_metadata, events,
};
use reqwest::header::HeaderMap;
use serde::Serialize;
use serde_json::{Map, Value};

// 同一来源的多个头照常透传，只有值一致才能用来决定本地传输策略
fn explicit_guardian_role<'a>(
    first: &[u8],
    mut remaining: impl Iterator<Item = &'a [u8]>,
) -> Option<CodexGuardianRole> {
    if remaining.any(|value| value != first) {
        return None;
    }
    match first {
        b"reviewer" => Some(CodexGuardianRole::Reviewer),
        b"classifier" => Some(CodexGuardianRole::Classifier),
        _ => None,
    }
}

/// Responses WebSocket 用于回传同一 turn 不透明状态的官方 client metadata 键
pub(crate) const X_CODEX_TURN_STATE_CLIENT_METADATA_KEY: &str = "x-codex-turn-state";
/// Codex 自动审批（Guardian）请求声明的子代理类型
const GUARDIAN_SUBAGENT_KIND: &str = "guardian";
/// 分组显式覆盖后的档位；强制加速仅使用所选账号对该模型的目录声明
pub(crate) fn fast_policy_tier(
    mode: FastMode,
    current: Option<&Value>,
    advertises: impl Fn(&str) -> bool,
) -> Option<&'static str> {
    let target = match (mode, current) {
        (FastMode::Ultrafast, _) if advertises("ultrafast") => "ultrafast",
        (FastMode::Enabled | FastMode::Ultrafast, _) if advertises("priority") => "priority",
        (FastMode::Enabled | FastMode::Ultrafast, Some(_)) => "default",
        (FastMode::Disabled, Some(Value::String(tier)))
            if ["priority", "fast", "ultrafast"]
                .iter()
                .any(|name| tier.trim().eq_ignore_ascii_case(name)) =>
        {
            "default"
        }
        _ => return None,
    };
    (current.and_then(Value::as_str) != Some(target)).then_some(target)
}

/// 连接内历史按实际负责回填的协议匹配，中间件自行转换的请求沿用原生协议
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum HistoryProtocol {
    Responses,
    Chat,
}

/// Codex Responses 上游请求体
///
/// 发往上游的 Responses 请求
/// `body` 持有客户端原始 JSON object，逐字段（含顺序、
/// 含未知字段）透传上游，是上游请求体的唯一来源；`use_websocket`/`force_http_sse`
/// 仅用于本地传输选择，不写入 body
/// 常用字段通过访问器方法读写
/// 普通客户端请求不修改 body；模型路由只写入明确受控字段
///
/// 其余字段是代理控制状态，不进上游 body（原 `#[serde(skip)]` 字段）
#[derive(Clone)]
pub struct CodexResponsesRequest {
    /// 上游请求体（唯一真相源）
    body: Map<String, Value>,
    /// API 边界保存、Provider 逐条恢复的普通客户端请求头
    pub(crate) passthrough_headers: HeaderMap,
    /// 原始请求的 Guardian 身份，保留 HTTP 两侧冲突和 WS 帧边界的判定结果
    pub(crate) guardian_role: Option<CodexGuardianRole>,
    pub(crate) account_switched: bool,
    /// 是否由客户端显式提供了 prompt cache key
    pub explicit_prompt_cache_key: bool,
    /// 客户端会话 ID
    pub client_conversation_id: Option<String>,
    /// 客户端 session ID，仅保留在受控本地上下文
    pub client_session_id: Option<String>,
    /// 官方元数据中的逻辑会话身份，独立于缓存路由键
    pub client_account_session_id: Option<String>,
    /// 后代线程身份，用于严格模式下只跟随会话账号
    pub client_account_follow_only: bool,
    /// 客户端 thread ID，仅保留在受控本地上下文
    pub client_thread_id: Option<String>,
    /// 客户端 request ID，仅保留在受控本地上下文
    pub client_request_id: Option<String>,
    /// 连接池和 affinity 使用的本地会话身份，不发送上游
    pub local_conversation_id: Option<String>,
    /// 变体身份键
    pub variant_identity: Option<String>,
    /// 代理侧识别的客户端 IP，仅用于管理端使用记录展示
    pub client_ip: Option<String>,
    /// 客户端 User-Agent，仅用于管理端使用记录展示
    pub client_user_agent: Option<String>,
    /// 已鉴权 Client Key 的稳定 ID，用于约束连接内的历史续接
    pub client_api_key_id: Option<String>,
    pub(crate) history_protocol: HistoryProtocol,
    /// 自动续接被拒绝后用新连接发送完整输入，并从本轮重新建立历史
    pub(crate) fresh_http_history: bool,
    pub(crate) string_digests: std::sync::Weak<gateway_protocol::request::StringDigests>,
    /// 是否偏好 WebSocket 传输
    pub use_websocket: bool,
    /// 是否强制 HTTP SSE
    pub force_http_sse: bool,
    /// turn state 透传头
    pub turn_state: Option<String>,
    /// turn metadata 透传头
    pub turn_metadata: Option<String>,
    /// 实际入站为 WS 帧时，观测优先使用本帧的轮次元数据
    pub(crate) websocket_frame: bool,
    /// 下游 `version` 扩展头；存在时上游值由 Desktop 版本画像统一生成
    pub version: Option<String>,
    /// Responses Lite 请求语义；HTTP 使用 header，WebSocket 使用 client metadata 投影
    pub responses_lite: Option<String>,
    /// Memory consolidation 请求语义；HTTP 与 WebSocket opening 均使用 header
    pub memgen_request: Option<String>,
    /// Codex window ID
    pub codex_window_id: Option<String>,
    /// 代理分配的下游 WebSocket 连接 ID，仅用于隔离本地连接池通道
    pub downstream_websocket_connection_id: Option<String>,
    /// 父线程 ID
    pub parent_thread_id: Option<String>,
    /// 已知 previous response 的持久化范围，仅用于本地 transport 校验
    pub previous_response_scope: Option<PreviousResponseScope>,
    /// 仅在 Core 允许原连接重试时，等待 Provider 判定失败帧能否安全重放
    pub(crate) defer_failed_continuation: bool,
    pub(crate) socket_attempt: Option<Box<SocketAttempt>>,
}

impl fmt::Debug for CodexResponsesRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CodexResponsesRequest")
            .field("body", &"<not included in Debug>")
            .field("explicit_prompt_cache_key", &self.explicit_prompt_cache_key)
            .field(
                "has_local_conversation_id",
                &self.local_conversation_id.is_some(),
            )
            .field("use_websocket", &self.use_websocket)
            .field("force_http_sse", &self.force_http_sse)
            .finish()
    }
}

/// 只在 Provider 私有会话状态传递，不进入客户端或上游报文
#[derive(Clone, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
pub(crate) struct SocketLocation {
    pub(crate) instance: String,
    pub(crate) connection: String,
    pub(crate) generation: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SocketAttempt {
    pub(crate) previous: Option<SocketLocation>,
    pub(crate) request: String,
    pub(crate) attempt: u32,
    pub(crate) deadline: Option<std::time::SystemTime>,
}

/// previous response 在上游的可续接范围
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreviousResponseScope {
    Persisted,
    ConnectionLocal,
    ExternalUnknown,
}

impl Serialize for CodexResponsesRequest {
    /// 上游 body 序列化即原始 `body` map（HTTP SSE 直发；WebSocket 在外层前置 `type`）
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.body.serialize(serializer)
    }
}

// 只按本轮最终发送的字段预留，增量续接不为已省略的历史分配空间
// 估算偏差交给 Vec 正常扩容，实际字节仍只由 serde_json 生成
pub(in crate::transport) fn encode_request_body(
    body: &impl Serialize,
    fields: Option<&Map<String, Value>>,
) -> Result<Vec<u8>, serde_json::Error> {
    struct Buffer {
        bytes: Vec<u8>,
        unescaped: usize,
    }

    impl std::io::Write for Buffer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            let capacity = self.bytes.capacity();
            if bytes.len() > capacity - self.bytes.len() {
                // 只对转义多出的部分做倍增，避免为少量换行和引号将整份历史翻倍
                let extra = (capacity - self.unescaped).max(self.unescaped / 8);
                self.bytes.reserve_exact(bytes.len().max(extra));
            }
            self.bytes.write(bytes)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let unescaped = fields.map_or(0, object_size_hint);
    let mut encoded = Buffer {
        bytes: Vec::with_capacity((unescaped + 32).max(128)),
        unescaped,
    };
    serde_json::to_writer(&mut encoded, body)?;
    Ok(encoded.bytes)
}

fn object_size_hint(fields: &Map<String, Value>) -> usize {
    fields
        .iter()
        .map(|(key, value)| key.len() + 4 + value_size_hint(value))
        .sum::<usize>()
        + 2
}

fn value_size_hint(value: &Value) -> usize {
    match value {
        Value::Object(fields) => object_size_hint(fields),
        Value::Array(items) => {
            items
                .iter()
                .map(|item| value_size_hint(item) + 1)
                .sum::<usize>()
                + 2
        }
        Value::String(text) => text.len() + 2,
        Value::Number(number) => number.as_str().len(),
        Value::Bool(_) => 5,
        Value::Null => 4,
    }
}

/// Codex Responses 请求对上游传输的显式要求
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportRequirement {
    /// 客户端显式要求 HTTP
    HttpRequired,
    /// `generate=false + store=false` 预热必须保留在同一条 WebSocket
    ExplicitWebSocketWarmup,
    /// 客户端 WebSocket 的非持久化新链，默认在池化连接上建立后续续接状态
    /// Provider 可在发送前对 OAuth 大新链选择 HTTP，后续由客户端完整重放
    WebSocketNewChain,
    /// 只能使用持有指定 connection-local response 的精确 WebSocket
    ExactWebSocketContinuation,
    /// previous response 已持久化，允许 WebSocket 或 HTTP/2
    PersistedContinuation,
    /// previous response 的所有权未知，只允许当前选定账号原样尝试
    ExternalUnknown,
    /// 没有 previous response 的普通新链
    NewChain,
}

impl TransportRequirement {
    /// 默认是否要求 WebSocket；Provider 的 OAuth 大新链预检可在发送前选择 HTTP
    pub fn requires_websocket(self) -> bool {
        matches!(
            self,
            Self::ExplicitWebSocketWarmup
                | Self::WebSocketNewChain
                | Self::ExactWebSocketContinuation
        )
    }

    /// WebSocket 尚未发送 payload 时失败，是否允许切到同账号 HTTP/2
    pub fn allows_pre_send_http_fallback(self) -> bool {
        matches!(
            self,
            Self::PersistedContinuation | Self::ExternalUnknown | Self::NewChain
        )
    }

    /// 无续接依赖的新请求可以在明确的连接级拒绝后重新建连
    pub fn allows_connection_restart(self) -> bool {
        matches!(self, Self::NewChain | Self::WebSocketNewChain)
    }

    /// 用于审计与遥测的稳定名称
    pub fn as_str(self) -> &'static str {
        match self {
            Self::HttpRequired => "http_required",
            Self::ExplicitWebSocketWarmup => "explicit_websocket_warmup",
            Self::WebSocketNewChain => "websocket_new_chain",
            Self::ExactWebSocketContinuation => "exact_websocket_continuation",
            Self::PersistedContinuation => "persisted_continuation",
            Self::ExternalUnknown => "external_unknown",
            Self::NewChain => "new_chain",
        }
    }
}

/// 以出站请求实际使用的存储方式确定传输要求
pub fn transport_requirement(request: &CodexResponsesRequest) -> TransportRequirement {
    ResponseFields(request.body()).transport_requirement(
        request.force_http_sse,
        request.downstream_websocket_connection_id.is_some(),
        request.previous_response_scope,
    )
}

/// 选号与出站共用字段解释，选号不需要复制和规范化整份消息历史
pub(crate) struct ResponseFields<'a>(pub(crate) &'a Map<String, Value>);

impl<'a> ResponseFields<'a> {
    fn store(&self) -> bool {
        self.0
            .get("store")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    fn generate(&self) -> bool {
        self.0
            .get("generate")
            .and_then(Value::as_bool)
            .unwrap_or(true)
    }

    pub(crate) fn previous_response_id(&self) -> Option<&'a str> {
        self.0.get("previous_response_id").and_then(Value::as_str)
    }

    pub(crate) fn service_tier(&self) -> Option<&'a str> {
        self.0.get("service_tier").and_then(Value::as_str)
    }

    fn subagent_kind(&self, turn_metadata: Option<&str>) -> Option<String> {
        gateway_protocol::openai::codex::turn_subagent_kind(self.0, turn_metadata).or_else(|| {
            self.0
                .get("client_metadata")
                .and_then(Value::as_object)
                .and_then(|metadata| metadata.get("x-openai-subagent"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        })
    }

    pub(crate) fn incoming_guardian(&self, context: &Map<String, Value>) -> bool {
        self.subagent_kind(gateway_protocol::openai::context_turn_metadata(
            self.0, context,
        ))
        .as_deref()
            == Some(GUARDIAN_SUBAGENT_KIND)
    }

    pub(crate) fn incoming_transport(&self, context: &Map<String, Value>) -> TransportRequirement {
        self.transport_requirement(
            context.get("use_websocket").and_then(Value::as_bool) == Some(false),
            context
                .get("downstream_websocket_connection_id")
                .is_some_and(Value::is_string),
            None,
        )
    }

    fn transport_requirement(
        &self,
        force_http_sse: bool,
        downstream_websocket: bool,
        scope: Option<PreviousResponseScope>,
    ) -> TransportRequirement {
        let store = self.store();
        let warmup = !self.generate() && !store;
        if force_http_sse && !warmup {
            return TransportRequirement::HttpRequired;
        }
        match (self.previous_response_id(), scope) {
            // 预热同样会使用已有历史，原连接约束优先于普通预热
            (Some(_), Some(PreviousResponseScope::ConnectionLocal)) => {
                TransportRequirement::ExactWebSocketContinuation
            }
            _ if warmup => TransportRequirement::ExplicitWebSocketWarmup,
            (Some(_), Some(PreviousResponseScope::Persisted)) => {
                TransportRequirement::PersistedContinuation
            }
            (Some(_), _) => TransportRequirement::ExternalUnknown,
            // HTTP store=false 的成功响应无法在池化 WebSocket 上续接，默认不走 HTTP 快路径；
            // Provider 的 OAuth 大新链预检例外通过客户端完整重放恢复后续请求
            (None, _) if downstream_websocket && !store => TransportRequirement::WebSocketNewChain,
            (None, _) => TransportRequirement::NewChain,
        }
    }
}

/// 仅空响应前导和元数据可在已交付后被下一次尝试替换
pub(crate) fn is_replaceable_response_prelude(event_type: &str, value: &Value) -> bool {
    match event_type {
        // 两类官方元数据都不代表输出，轮次与安全状态仍随原始事件交付
        "codex.response.metadata" | "response.metadata" | "codex.rate_limits" => true,
        "response.created" | "response.in_progress" => value
            .pointer("/response/output")
            .is_none_or(|output| output.as_array().is_some_and(Vec::is_empty)),
        _ => false,
    }
}

/// Responses 响应载荷与实际内容的观测信号
///
/// `response_data` 表示收到非空响应载荷；`semantic_output` 仍要求
/// 实际内容，供重试与交付边界使用，不能与首字观测互换
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ResponseEventSignals {
    pub protocol_progress: bool,
    pub response_data: bool,
    pub semantic_output: bool,
    pub reasoning_output: bool,
    pub text_output: bool,
}

/// 仅使用同一条完成响应的官方时间戳计算响应耗时
///
/// 整数秒时间戳可能得到零跨度，缺失、倒序或无法落盘的时间均保留未知
pub(crate) fn response_duration_ms(value: &Value) -> Option<u64> {
    let response = value.get("response")?;
    let created_at = response.get("created_at")?.as_f64()?;
    let completed_at = response.get("completed_at")?.as_f64()?;
    if created_at < 0.0 || completed_at <= created_at {
        return None;
    }
    let duration = Duration::try_from_secs_f64(completed_at - created_at).ok()?;
    let millis = i64::try_from(duration.as_millis()).ok()?;
    (millis > 0).then_some(millis as u64)
}

/// 官方专项计时快照，毫秒小数按原始值保存，各层级不可混算
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct ResponseTimingMetrics {
    pub upstream_api_overhead_ms: Option<f64>,
    pub upstream_engine_ms: Option<f64>,
    pub upstream_model_ttft_ms: Option<f64>,
    pub upstream_model_generation_ms: Option<f64>,
    pub upstream_pre_visible_inference_ms: Option<f64>,
}

impl ResponseTimingMetrics {
    pub(crate) fn from_event(value: &Value) -> Self {
        let Some(metrics) = value.get("timing_metrics") else {
            return Self::default();
        };
        let valid_milliseconds =
            |value: &f64| value.is_finite() && *value >= 0.0 && *value < i64::MAX as f64;
        let milliseconds =
            |source: &Value, key: &str| source.get(key)?.as_f64().filter(valid_milliseconds);
        if let Some(path) = metrics.get("critical_path") {
            // 外层 logical_turn 可累计多次响应与工具等待，只取完整的当前响应阶段
            if path.get("scope").and_then(Value::as_str) != Some("response")
                || path.get("coverage").and_then(Value::as_str) != Some("complete")
                || path.get("boundary_type").and_then(Value::as_str)
                    != Some("actionable_output_item_done")
            {
                return Self::default();
            }
            // API 开销由推理前与其他处理构成，缺少任一分项时不能按零补齐
            let overhead = milliseconds(path, "responses_pre_inference_ms")
                .zip(milliseconds(path, "responses_other_ms"))
                .map(|(before, other)| before + other)
                .filter(valid_milliseconds);
            return Self {
                upstream_api_overhead_ms: overhead,
                upstream_engine_ms: milliseconds(path, "engine_wall_ms"),
                ..Self::default()
            };
        }
        // 直接返回的专项指标保留原口径，明确标为整轮累计的值不能归入单次请求
        if metrics
            .get("timing_scope")
            .is_some_and(|scope| scope.as_str() != Some("response"))
        {
            return Self::default();
        }
        Self {
            upstream_api_overhead_ms: milliseconds(
                metrics,
                "responses_duration_excl_engine_and_client_tool_time_ms",
            ),
            upstream_engine_ms: milliseconds(metrics, "engine_service_total_ms"),
            ..Self::default()
        }
    }

    pub(crate) fn merge(&mut self, incoming: Self) {
        if incoming.upstream_api_overhead_ms.is_some() {
            self.upstream_api_overhead_ms = incoming.upstream_api_overhead_ms;
        }
        if incoming.upstream_engine_ms.is_some() {
            self.upstream_engine_ms = incoming.upstream_engine_ms;
        }
    }
}

/// 从已解析的 Responses 事件提取计时语义
///
/// 首响应载荷由解码器在 JSON 解析前观测
/// 语义输出仍要求文本、推理、工具参数、图片结果或工具执行
pub fn response_event_signals(event_type: Option<&str>, value: &Value) -> ResponseEventSignals {
    let mut signals = ResponseEventSignals {
        protocol_progress: !matches!(event_type, Some("response.failed" | "error")),
        ..ResponseEventSignals::default()
    };
    match event_type {
        Some("response.output_text.delta") => {
            signals.text_output = non_empty_string(value.get("delta"));
            signals.semantic_output = signals.text_output;
        }
        Some("response.output_text.done") => {
            signals.text_output = non_empty_string(value.get("text"));
            signals.semantic_output = signals.text_output;
        }
        Some("response.refusal.delta") => {
            signals.text_output = non_empty_string(value.get("delta"));
            signals.semantic_output = signals.text_output;
        }
        Some("response.refusal.done") => {
            signals.text_output = non_empty_string(value.get("refusal"));
            signals.semantic_output = signals.text_output;
        }
        Some("response.reasoning_summary_text.delta" | "response.reasoning_text.delta") => {
            signals.reasoning_output = non_empty_string(value.get("delta"));
            signals.semantic_output = signals.reasoning_output;
        }
        Some("response.reasoning_summary_text.done" | "response.reasoning_text.done") => {
            signals.reasoning_output =
                non_empty_string(value.get("text").or_else(|| value.get("summary")));
            signals.semantic_output = signals.reasoning_output;
        }
        Some(
            "response.function_call_arguments.delta" | "response.custom_tool_call_input.delta",
        ) => {
            signals.semantic_output = non_empty_string(value.get("delta"));
        }
        Some("response.function_call_arguments.done") => {
            signals.semantic_output = non_empty_string(value.get("arguments"));
        }
        Some("response.custom_tool_call_input.done") => {
            signals.semantic_output = non_empty_string(value.get("input"));
        }
        Some("response.image_generation_call.partial_image") => {
            signals.semantic_output = non_empty_string(
                value
                    .get("partial_image_b64")
                    .or_else(|| value.get("partial_image")),
            );
        }
        Some("response.output_item.done") => {
            if let Some(item) = value.get("item") {
                merge_output_signals(&mut signals, output_item_signals(item));
            }
        }
        Some("response.content_part.done") => {
            if let Some(part) = value.get("part") {
                merge_output_signals(&mut signals, output_item_signals(part));
            }
        }
        Some("response.completed" | "response.incomplete") => {
            if let Some(items) = value.pointer("/response/output").and_then(Value::as_array) {
                merge_output_signals(&mut signals, output_items_signals(items));
            }
        }
        Some(event_type) if event_type.ends_with(".delta") => {
            signals.semantic_output = non_empty_semantic_value(value.get("delta"));
        }
        Some(event_type) if event_type.ends_with(".done") => {
            signals.semantic_output = [
                "text",
                "refusal",
                "arguments",
                "input",
                "transcript",
                "data",
                "output",
                "result",
            ]
            .into_iter()
            .any(|field| non_empty_semantic_value(value.get(field)));
        }
        Some(event_type) if is_tool_execution_event(event_type) => {
            signals.semantic_output = true;
        }
        _ => {}
    }
    signals
}

fn merge_output_signals(target: &mut ResponseEventSignals, source: ResponseEventSignals) {
    target.semantic_output |= source.semantic_output;
    target.reasoning_output |= source.reasoning_output;
    target.text_output |= source.text_output;
}

fn output_items_signals(items: &[Value]) -> ResponseEventSignals {
    items
        .iter()
        .fold(ResponseEventSignals::default(), |mut signals, item| {
            merge_output_signals(&mut signals, output_item_signals(item));
            signals
        })
}

fn output_item_signals(item: &Value) -> ResponseEventSignals {
    let mut signals = ResponseEventSignals::default();
    match item.get("type").and_then(Value::as_str) {
        Some("output_text" | "text") => {
            signals.text_output = non_empty_string(item.get("text"));
            signals.semantic_output = signals.text_output;
        }
        Some("reasoning") => {
            signals.reasoning_output = non_empty_semantic_value(item.get("text"))
                || non_empty_semantic_value(item.get("summary"));
            signals.semantic_output = signals.reasoning_output;
        }
        Some("refusal") => {
            signals.text_output =
                non_empty_string(item.get("refusal")) || non_empty_string(item.get("text"));
            signals.semantic_output = signals.text_output;
        }
        Some(item_type) if item_type.ends_with("_call") => {
            // done 的工具调用本身已进入不可安全重试的语义边界；不依赖每种工具的字段表
            signals.semantic_output = true;
        }
        _ => {
            if let Some(items) = item.get("content").and_then(Value::as_array) {
                merge_output_signals(&mut signals, output_items_signals(items));
            }
        }
    }
    signals
}

fn non_empty_string(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_str)
        .is_some_and(|value| !value.is_empty())
}

fn non_empty_semantic_value(value: Option<&Value>) -> bool {
    match value {
        Some(Value::String(value)) => !value.is_empty(),
        Some(Value::Array(value)) => !value.is_empty(),
        Some(Value::Object(value)) => !value.is_empty(),
        Some(Value::Number(_) | Value::Bool(_)) => true,
        Some(Value::Null) | None => false,
    }
}

fn is_tool_execution_event(event_type: &str) -> bool {
    let Some((call_type, phase)) = event_type
        .strip_prefix("response.")
        .and_then(|event| event.rsplit_once('.'))
    else {
        return false;
    };
    call_type.ends_with("_call")
        && matches!(
            phase,
            "in_progress" | "searching" | "interpreting" | "completed" | "failed"
        )
}

/// 上游用量拒绝标明的时间边界与窗口时长，两者可独立缺失
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct UsageLimitWindow {
    pub(crate) reset_at: Option<std::time::SystemTime>,
    pub(crate) minutes: Option<u16>,
}

impl UsageLimitWindow {
    pub(crate) fn from_payload(value: &Value) -> Self {
        let error = upstream_error_object(value);
        let reset_at = error
            .get("resets_at")
            .and_then(Value::as_i64)
            .filter(|seconds| *seconds >= 0)
            .and_then(|seconds| chrono::DateTime::from_timestamp(seconds, 0))
            .map(Into::into);
        let mut window = Self {
            reset_at,
            minutes: error
                .get("limit_window_minutes")
                .and_then(Value::as_u64)
                .and_then(|minutes| u16::try_from(minutes).ok())
                .filter(|minutes| *minutes > 0),
        };
        if let Some(headers) = value.get("headers").and_then(Value::as_object) {
            window = window.for_headers(
                headers
                    .iter()
                    .filter_map(|(key, value)| Some((key.as_str(), value.as_str()?))),
            );
        }
        window
    }

    pub(crate) fn for_headers<'a>(
        mut self,
        mut headers: impl Iterator<Item = (&'a str, &'a str)>,
    ) -> Self {
        // 具名桶即使与通用窗口周期相同，也不能当作通用窗口的耗尽证据
        if headers.any(|(name, value)| {
            name.eq_ignore_ascii_case("x-codex-active-limit")
                && !value.trim().eq_ignore_ascii_case("codex")
        }) {
            self.minutes = None;
        }
        self
    }
}

/// Codex Responses SSE 失败事件
#[derive(Clone, PartialEq, Eq)]
pub struct ResponsesSseFailure {
    /// SSE event 名称
    pub event: String,
    /// 上游错误消息
    pub message: String,
    /// 上游错误码
    pub upstream_code: Option<String>,
    /// 上游显式 message，保留缺失与空串的区别
    pub upstream_message: Option<String>,
    /// 上游显式错误类型；不从业务码推导
    pub upstream_type: Option<String>,
    /// 上游显式状态码；不从业务码或错误类型推导
    pub explicit_status_code: Option<u16>,
    pub(crate) usage_limit: UsageLimitWindow,
    /// 上游显式重试间隔，或从官方限流消息中解析出的重试间隔
    pub retry_after_seconds: Option<u64>,
    /// 上游 `x-retry-metadata: NO_MORE_RETRY`，与重试间隔独立
    pub no_more_retry: bool,
    /// 当前错误事件自身携带的请求 ID；不是连接 opening ID
    pub(crate) request_id: Option<String>,
    /// 上游错误事件的原始 JSON data；只应在明确的失败审计边界读取
    raw_body: String,
}

impl fmt::Debug for ResponsesSseFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ResponsesSseFailure")
            .field("event", &self.event)
            .field("message", &"<redacted>")
            .field("has_upstream_code", &self.upstream_code.is_some())
            .field("has_upstream_type", &self.upstream_type.is_some())
            .field("explicit_status_code", &self.explicit_status_code)
            .field("retry_after_seconds", &self.retry_after_seconds)
            .field("no_more_retry", &self.no_more_retry)
            .finish()
    }
}

impl ResponsesSseFailure {
    pub fn from_event(event: &str, value: &Value) -> Self {
        Self::from_raw_event(event, &value.to_string(), value)
    }

    pub(crate) fn from_raw_event(event: &str, raw_body: &str, value: &Value) -> Self {
        Self {
            event: event.to_string(),
            message: failure_message(value)
                .unwrap_or_else(|| "The upstream response stream failed.".into()),
            upstream_code: failure_code(value),
            upstream_message: failure_message(value),
            upstream_type: failure_type(value),
            explicit_status_code: failure_explicit_status_code(value),
            usage_limit: UsageLimitWindow::from_payload(value),
            retry_after_seconds: events::retry_after_seconds_from_value(value),
            no_more_retry: events::upstream_no_more_retry(value),
            request_id:
                crate::transport::diagnostics::CodexUpstreamDiagnostics::error_event_request_id(
                    value,
                ),
            raw_body: raw_body.to_owned(),
        }
    }

    /// 返回上游错误事件未经重编码的 JSON data
    #[must_use]
    pub fn raw_body(&self) -> &str {
        &self.raw_body
    }
}

fn failure_message(value: &Value) -> Option<String> {
    value
        .pointer("/response/error/message")
        .or_else(|| value.pointer("/error/message"))
        .or_else(|| value.get("message"))
        .and_then(Value::as_str)
        .map(ToString::to_string)
}

fn failure_code(value: &Value) -> Option<String> {
    value
        .pointer("/response/error/code")
        .or_else(|| value.pointer("/error/code"))
        .or_else(|| value.get("code"))
        .and_then(Value::as_str)
        .map(ToString::to_string)
}

fn failure_type(value: &Value) -> Option<String> {
    failure_error(value)
        .and_then(|error| error.get("type"))
        .and_then(Value::as_str)
        .map(ToString::to_string)
}

fn failure_explicit_status_code(value: &Value) -> Option<u16> {
    value
        .get("status")
        .or_else(|| value.get("status_code"))
        .and_then(Value::as_u64)
        .and_then(|status| u16::try_from(status).ok())
}

pub(crate) fn upstream_error_object(value: &Value) -> &Value {
    failure_error(value)
        .or_else(|| value.get("detail"))
        .unwrap_or(value)
}

fn failure_error(value: &Value) -> Option<&Value> {
    value
        .pointer("/response/error")
        .or_else(|| value.get("error"))
}

impl CodexResponsesRequest {
    /// 从客户端原始 Responses JSON object 构造上游请求
    ///
    /// 客户端提供的字段（含未知字段）原样保留在 `body` 中透传上游
    /// 协议默认值仅由类型化访问器在本地解释，不写回上游正文
    pub fn from_body(body: Map<String, Value>) -> Self {
        Self {
            body,
            passthrough_headers: HeaderMap::new(),
            guardian_role: None,
            account_switched: false,
            explicit_prompt_cache_key: false,
            client_conversation_id: None,
            client_session_id: None,
            client_account_session_id: None,
            client_account_follow_only: false,
            client_thread_id: None,
            client_request_id: None,
            local_conversation_id: None,
            variant_identity: None,
            client_ip: None,
            client_user_agent: None,
            client_api_key_id: None,
            history_protocol: HistoryProtocol::Responses,
            fresh_http_history: false,
            string_digests: std::sync::Weak::new(),
            use_websocket: false,
            force_http_sse: false,
            turn_state: None,
            turn_metadata: None,
            websocket_frame: false,
            version: None,
            responses_lite: None,
            memgen_request: None,
            codex_window_id: None,
            downstream_websocket_connection_id: None,
            parent_thread_id: None,
            previous_response_scope: None,
            defer_failed_continuation: false,
            socket_attempt: None,
        }
    }

    /// 上游 body 的只读视图
    pub fn body(&self) -> &Map<String, Value> {
        &self.body
    }

    /// Provider adapter 编码阶段写入已经白名单校验的上游字段
    pub(crate) fn body_mut(&mut self) -> &mut Map<String, Value> {
        &mut self.body
    }

    // --- body 字段类型化访问器（上游语义字段，透传不重写）---

    /// 模型名
    pub fn model(&self) -> &str {
        self.body
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or_default()
    }

    /// 指令文本（缺省空串）
    pub fn instructions(&self) -> &str {
        self.body
            .get("instructions")
            .and_then(Value::as_str)
            .unwrap_or_default()
    }

    /// 输入条目切片（非数组时为空）
    pub fn input(&self) -> &[Value] {
        self.body
            .get("input")
            .and_then(Value::as_array)
            .map_or(&[], Vec::as_slice)
    }

    /// 是否流式返回
    pub fn stream(&self) -> bool {
        self.body
            .get("stream")
            .and_then(Value::as_bool)
            .unwrap_or(true)
    }

    /// 是否要求上游存储响应
    pub fn store(&self) -> bool {
        ResponseFields(self.body()).store()
    }

    /// 是否实际生成模型响应；官方预热请求会显式传入 `false`
    pub fn generate(&self) -> bool {
        ResponseFields(self.body()).generate()
    }

    /// reasoning 配置（透传，不规整）
    pub fn reasoning(&self) -> Option<&Value> {
        self.body.get("reasoning")
    }

    /// 工具定义数组（非数组或空时 None）
    pub fn tools(&self) -> Option<&[Value]> {
        self.body
            .get("tools")
            .and_then(Value::as_array)
            .filter(|tools| !tools.is_empty())
            .map(Vec::as_slice)
    }

    /// include 列表（透传原值）
    pub fn include(&self) -> Option<&Value> {
        self.body.get("include")
    }

    /// service tier（透传原值）
    pub fn service_tier(&self) -> Option<&str> {
        ResponseFields(self.body()).service_tier()
    }

    /// 前一个 response ID
    pub fn previous_response_id(&self) -> Option<&str> {
        ResponseFields(self.body()).previous_response_id()
    }

    /// 设置 / 清除前一个 response ID
    pub fn set_previous_response_id(&mut self, previous_response_id: Option<String>) {
        match previous_response_id {
            Some(value) => {
                self.body
                    .insert("previous_response_id".to_string(), Value::String(value));
            }
            None => {
                self.body.remove("previous_response_id");
                self.previous_response_scope = None;
            }
        }
    }

    /// 提示缓存键
    pub fn prompt_cache_key(&self) -> Option<&str> {
        gateway_protocol::request::prompt_cache_key(&self.body)
    }

    /// client metadata（透传原值）
    pub fn client_metadata(&self) -> Option<&Value> {
        self.body.get("client_metadata")
    }

    /// 提取 Codex 请求类型、子代理类型、推理预设与压缩语义
    pub fn semantics(
        &self,
        previous_reasoning_effort_override: Option<&str>,
    ) -> CodexRequestSemantics {
        codex_responses_request_semantics_with_turn_metadata(
            self.body(),
            gateway_protocol::openai::observed_turn_metadata(
                self.body(),
                self.turn_metadata.as_deref(),
                self.websocket_frame,
            ),
            previous_reasoning_effort_override,
        )
    }

    /// 返回请求语义与 child transport 隔离所用的子代理区分值
    ///
    /// Codex 原生请求在 turn metadata 中声明 `subagent_kind`；兼容客户端也可通过
    /// `client_metadata.x-openai-subagent` 声明同一语义
    /// 它不拆分根会话的账号首选项；
    /// `thread_spawn` 仍用它派生独立 WebSocket/continuation transport identity
    pub fn subagent_kind(&self) -> Option<String> {
        ResponseFields(self.body()).subagent_kind(gateway_protocol::openai::observed_turn_metadata(
            self.body(),
            self.turn_metadata.as_deref(),
            self.websocket_frame,
        ))
    }

    /// Codex 执行命令前的 Guardian 自动审批请求；客户端以 `guardian` 子代理类型声明
    pub fn is_guardian(&self) -> bool {
        self.subagent_kind().as_deref() == Some(GUARDIAN_SUBAGENT_KIND)
    }

    /// Codex 仅为实际选中的专用审核模型补 reviewer 标记，显式头及中间件仍有各自的覆盖权
    pub(crate) fn effective_guardian_role(
        &self,
        middleware_headers: &[MiddlewareHeader],
    ) -> Option<CodexGuardianRole> {
        const HEADER: &str = "x-codex-guardian";
        let mut overrides = middleware_headers
            .iter()
            .filter(|header| header.name().eq_ignore_ascii_case(HEADER))
            .map(|header| header.value().as_ref());
        if let Some(first) = overrides.next() {
            return explicit_guardian_role(first, overrides);
        }
        let mut client = self
            .passthrough_headers
            .get_all(HEADER)
            .iter()
            .map(|v| v.as_bytes());
        if let Some(first) = client.next() {
            return explicit_guardian_role(first, client);
        }
        self.guardian_role.filter(|role| {
            *role != CodexGuardianRole::Reviewer || self.model() == CODEX_AUTO_REVIEW_MODEL
        })
    }

    /// 设置 / 合并 client metadata
    pub fn set_client_metadata(&mut self, client_metadata: Option<Value>) {
        match client_metadata {
            Some(value) => {
                self.body.insert("client_metadata".to_string(), value);
            }
            None => {
                self.body.remove("client_metadata");
            }
        }
    }

    /// 替换客户端原本提供的账号身份字段；无法安全重建时删除该字段
    pub fn replace_existing_identity_field(&mut self, key: &str, value: Option<&str>) {
        if !self.body.contains_key(key) {
            return;
        }
        match value {
            Some(value) => {
                self.body
                    .insert(key.to_string(), Value::String(value.to_string()));
            }
            None => {
                self.body.remove(key);
            }
        }
    }
}
