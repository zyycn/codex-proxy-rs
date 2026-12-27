//! 核心 Generate operation 到 Codex Responses wire request 的严格编码

use std::{borrow::Cow, io};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use gateway_core::{operation::GenerateRequest, settings::OpenAiRequestCountry};
use gateway_protocol::http::is_transport_managed_request_header;
use gateway_protocol::openai::{
    CodexGuardianRole, OPENAI_PROTOCOL, WS_REQUEST_HEADER_RESPONSES_LITE_CLIENT_METADATA_KEY,
};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use roxmltree::Document;
use serde::Serialize as _;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::compat::{is_non_codex_request_header, normalize_codex_request_body};
use crate::profile::CodexRequestLocation;
use crate::transport::headers::is_managed_identity_header;
use crate::transport::protocol::responses::{
    CodexResponsesRequest, X_CODEX_TURN_STATE_CLIENT_METADATA_KEY,
};

pub(crate) const PASSTHROUGH_HEADERS_CONTEXT_KEY: &str = "opaque_request_headers";
const THREAD_SPAWN_SUBAGENT_KIND: &str = "thread_spawn";
const THREAD_SPAWN_CONVERSATION_PREFIX: &str = "thread-spawn:";
const ENVIRONMENT_CONTEXT_CONTENT_KIND: &str = "environments.environment_context";
const DESKTOP_TIME_CONTEXT_CONTENT_KIND: &str = "additional_content.codex_apps_client_time_context";

const CROSS_ACCOUNT_IDENTITY_KEYS: &[&str] = &[
    "authorization",
    "Authorization",
    "cookie",
    "Cookie",
    "chatgpt-account-id",
    "chatgpt_account_id",
    "chatgptAccountId",
    "account_id",
    "accountId",
    "user_id",
    "userId",
    "chatgpt_user_id",
    "chatgptUserId",
    "access_token",
    "accessToken",
    "session_token",
    "sessionToken",
    "refresh_token",
    "refreshToken",
    "id_token",
    "idToken",
    "token",
    "cookies",
    "cookie_header",
    "cookieHeader",
    "cf_clearance",
];

const TURN_STATE_KEYS: &[&str] = &["turnState", "turn_state", "x-codex-turn-state"];

const ACCOUNT_BOUND_STATE_KEYS: &[&str] = &[
    "previous_response_id",
    "previousResponseId",
    "response_id",
    "responseId",
    "conversation",
];

const TURN_METADATA_KEYS: &[&str] = &["turnMetadata", "turn_metadata", "x-codex-turn-metadata"];

const CROSS_ACCOUNT_CLIENT_HEADERS: &[&str] = &[
    "traceparent",
    "tracestate",
    "sentry-trace",
    "baggage",
    "x-openai-fedramp",
];

const INSTALLATION_ID_KEYS: &[&str] = &[
    "installation_id",
    "installationId",
    "x-codex-installation-id",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RequestAccountScope {
    Same,
    Different,
    Unknown,
}

impl RequestAccountScope {
    pub(crate) const fn can_reuse_account_state(self) -> bool {
        matches!(self, Self::Same)
    }
}

/// Provider 专属编码错误；不保存 prompt、schema 或 option 值
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum CodexRequestEncodeError {
    #[error("Codex request is missing its OpenAI protocol payload")]
    InvalidProtocolPayload,
}

pub fn encode_generate_request(
    request: &GenerateRequest,
    upstream_model: &str,
    location: Option<&CodexRequestLocation>,
) -> Result<CodexResponsesRequest, CodexRequestEncodeError> {
    let mut encoded = encode_generate_payload(request, upstream_model, || false)?;
    apply_codex_request_country(
        encoded.body_mut(),
        location,
        &OpenAiRequestCountry::default(),
    );
    align_structured_location_fields(encoded.body_mut(), location);
    Ok(encoded)
}

// 选号前保留下游国家字段的缺省、null 与显式值，位置和国家策略在原生出站时统一应用
pub(crate) fn encode_generate_payload(
    request: &GenerateRequest,
    upstream_model: &str,
    should_replace_none_with_low: impl FnOnce() -> bool,
) -> Result<CodexResponsesRequest, CodexRequestEncodeError> {
    let payload = request.protocol_payload();
    if payload.protocol() != OPENAI_PROTOCOL {
        return Err(CodexRequestEncodeError::InvalidProtocolPayload);
    }
    let mut body = payload.body().clone();
    body.insert("model".to_owned(), Value::String(upstream_model.to_owned()));
    normalize_codex_request_body(&mut body, should_replace_none_with_low);
    let mut encoded = CodexResponsesRequest::from_body(body);
    encoded.string_digests = request.string_digests();
    encoded.explicit_prompt_cache_key = encoded.prompt_cache_key().is_some();
    extract_request_context(&mut encoded);
    apply_protocol_context(&mut encoded, payload.context());
    Ok(encoded)
}

pub(crate) fn apply_codex_request_country(
    body: &mut Map<String, Value>,
    location: Option<&CodexRequestLocation>,
    country: &OpenAiRequestCountry,
) {
    match country {
        OpenAiRequestCountry::Default {} => {
            body.insert("request_country".into(), Value::Null);
        }
        OpenAiRequestCountry::Passthrough {} => {}
        OpenAiRequestCountry::FollowLocation {} => {
            body.insert(
                "request_country".into(),
                Value::from(location.map(|location| location.country.as_str())),
            );
        }
        OpenAiRequestCountry::Custom { country } => {
            body.insert("request_country".into(), Value::from(country.as_str()));
        }
    }
}

pub(crate) fn align_structured_location_fields(
    body: &mut Map<String, Value>,
    location: Option<&CodexRequestLocation>,
) {
    let Some(location) = location else { return };
    if let Some(input) = body.get_mut("input").and_then(Value::as_array_mut) {
        for item in input {
            align_time_context(item, location.timezone.name());
        }
    }
    if let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut) {
        for tool in tools {
            align_web_search_location(tool, location);
        }
    }
}

fn align_time_context(item: &mut Value, timezone: &str) {
    let Some(item) = item.as_object_mut() else {
        return;
    };
    // Desktop 将客户端时间放入独立 developer 上下文，不能只覆盖执行环境的 user 消息
    let (context_tag, content_kind) = match item.get("role").and_then(Value::as_str) {
        Some("user") => ("environment_context", ENVIRONMENT_CONTEXT_CONTENT_KIND),
        Some("developer") => (
            "codex_apps_client_time_context",
            DESKTOP_TIME_CONTEXT_CONTENT_KIND,
        ),
        _ => return,
    };
    let content_kinds = item
        .get("internal_chat_message_metadata_passthrough")
        .and_then(Value::as_object)
        .and_then(|metadata| metadata.get("content_item_kinds"))
        .and_then(Value::as_array)
        .map(|kinds| {
            kinds
                .iter()
                .map(|kind| kind.as_str().map(str::to_owned))
                .collect::<Vec<_>>()
        });
    let Some(content) = item.get_mut("content").and_then(Value::as_array_mut) else {
        return;
    };
    for (index, part) in content.iter_mut().enumerate() {
        // 官方自定义 Provider 会移除内容分类，缺省时仍按角色与完整上下文识别
        // 已有分类保持权威，不能覆盖显式标为普通文本或其他上下文的内容
        if let Some(kinds) = &content_kinds
            && kinds.get(index).and_then(Option::as_deref) != Some(content_kind)
        {
            continue;
        }
        let Some(part) = part.as_object_mut() else {
            continue;
        };
        if part.get("type").and_then(Value::as_str) != Some("input_text") {
            continue;
        }
        let Some(Value::String(text)) = part.get_mut("text") else {
            continue;
        };
        if let Some(aligned) = aligned_time_context(text, context_tag, timezone) {
            *text = aligned;
        }
    }
}

fn aligned_time_context(text: &str, context_tag: &str, timezone: &str) -> Option<String> {
    let trimmed = text.trim();
    if !trimmed.starts_with(&format!("<{context_tag}>"))
        || !trimmed.ends_with(&format!("</{context_tag}>"))
    {
        return None;
    }
    let document = Document::parse(text).ok()?;
    let root = document.root_element();
    if !root.has_tag_name(context_tag) {
        return None;
    }
    // 日期属于客户端生成该条上下文时的事实，不能用当前时间刷新历史并改变缓存前缀
    // 仅有日期无法确定跨时区换算所需的时间点，因此位置覆盖只改时区
    let mut replacements = root
        .children()
        .filter(|node| node.is_element() && node.tag_name().name() == "timezone")
        .map(|node| (node.range(), format!("<timezone>{timezone}</timezone>")))
        .collect::<Vec<_>>();
    if replacements.is_empty() {
        return None;
    }
    replacements.sort_unstable_by_key(|(range, _)| std::cmp::Reverse(range.start));
    let mut aligned = text.to_owned();
    for (range, replacement) in replacements {
        aligned.replace_range(range, &replacement);
    }
    Some(aligned)
}

fn align_web_search_location(tool: &mut Value, location: &CodexRequestLocation) {
    let Some(tool) = tool.as_object_mut() else {
        return;
    };
    let Some(tool_type) = tool.get("type").and_then(Value::as_str) else {
        return;
    };
    if tool_type != "web_search" && !tool_type.starts_with("web_search_") {
        return;
    }
    tool.insert(
        "user_location".to_owned(),
        json!({
            "type": "approximate",
            "country": location.country,
            "region": location.region,
            "city": location.city,
            "timezone": location.timezone.name(),
        }),
    );
}

fn extract_request_context(request: &mut CodexResponsesRequest) {
    let context = ExtractedRequestContext::from_body(request.body());
    request.turn_state = context.turn_state;
    request.turn_metadata = context.turn_metadata;
    request.version = context.version;
    request.codex_window_id = context.codex_window_id;
    request.parent_thread_id = context.parent_thread_id;
    request.client_request_id = context.client_request_id;
    request.responses_lite = context.responses_lite;
    request.memgen_request = context.memgen_request;
}

struct ExtractedRequestContext {
    turn_state: Option<String>,
    turn_metadata: Option<String>,
    version: Option<String>,
    codex_window_id: Option<String>,
    parent_thread_id: Option<String>,
    client_request_id: Option<String>,
    responses_lite: Option<String>,
    memgen_request: Option<String>,
}

impl ExtractedRequestContext {
    fn from_body(body: &Map<String, Value>) -> Self {
        let client_metadata = body.get("client_metadata").and_then(Value::as_object);
        Self {
            // 下游 WS 在每个 response.create 的 client_metadata 回传本轮路由状态
            turn_state: body_string(body, "turnState").or_else(|| {
                client_metadata.and_then(|metadata| {
                    string_value(metadata.get(X_CODEX_TURN_STATE_CLIENT_METADATA_KEY))
                })
            }),
            turn_metadata: body_string(body, "turnMetadata"),
            version: body_string(body, "version"),
            codex_window_id: body_string(body, "codexWindowId"),
            parent_thread_id: body_string(body, "parentThreadId"),
            client_request_id: body_string(body, "x-client-request-id"),
            // Responses Lite 在 WebSocket body 中的这个键是官方 header 投影，
            // 不是普通上下文字段的 metadata 回退
            responses_lite: client_metadata.and_then(|metadata| {
                string_value(metadata.get(WS_REQUEST_HEADER_RESPONSES_LITE_CLIENT_METADATA_KEY))
            }),
            // Memory consolidation 只由官方请求头提供；body 中同名字段不参与
            // transport 事实提取
            memgen_request: None,
        }
    }
}

fn body_string(body: &Map<String, Value>, key: &str) -> Option<String> {
    string_value(body.get(key))
}

fn string_value(value: Option<&Value>) -> Option<String> {
    value.and_then(Value::as_str).map(ToOwned::to_owned)
}

pub(crate) fn derive_conversation_anchor(
    request: &CodexResponsesRequest,
) -> Option<(&'static str, String)> {
    thread_spawn_conversation_anchor(request).or_else(|| {
        request
            .client_session_id
            .as_deref()
            .map(|value| ("session", value.to_owned()))
            .or_else(|| {
                request
                    .client_conversation_id
                    .as_deref()
                    .map(|value| ("conversation", value.to_owned()))
            })
            .or_else(|| {
                request
                    .client_thread_id
                    .as_deref()
                    .map(|value| ("thread", value.to_owned()))
            })
            .or_else(|| {
                request
                    .prompt_cache_key()
                    .map(|value| ("prompt-cache", value.to_owned()))
            })
            .or_else(|| derive_stable_conversation_key(request).map(|value| ("request", value)))
    })
}

/// `thread_spawn` 与父任务共享根会话，但它本身是独立的子任务执行
/// 因此子线程必须拥有独立的 continuation/WebSocket 传输身份；账号亲和另行派生
fn thread_spawn_conversation_anchor(
    request: &CodexResponsesRequest,
) -> Option<(&'static str, String)> {
    if request.subagent_kind().as_deref() != Some(THREAD_SPAWN_SUBAGENT_KIND) {
        return None;
    }

    request
        .client_thread_id
        .as_deref()
        .map(str::trim)
        .filter(|thread_id| !thread_id.is_empty())
        .map(|thread_id| {
            (
                "subagent-thread",
                format!("{THREAD_SPAWN_CONVERSATION_PREFIX}{thread_id}"),
            )
        })
}

const LEADING_SYSTEM_REMINDER_OPEN: &str = "<system-reminder>";
const LEADING_SYSTEM_REMINDER_CLOSE: &str = "</system-reminder>";

fn derive_stable_conversation_key(request: &CodexResponsesRequest) -> Option<String> {
    let instructions = request
        .instructions()
        .chars()
        .take(2_000)
        .collect::<String>();
    let first_user_text = first_user_text(request.input());
    let normalized = normalize_conversation_anchor_text(&first_user_text);
    let first_user_text = if normalized.is_empty() {
        first_user_text.as_ref()
    } else {
        normalized
    };
    if instructions.is_empty() && first_user_text.is_empty() {
        return None;
    }

    let mut hasher = Sha256::new();
    hasher.update(request.model().as_bytes());
    hasher.update(b"\0");
    hasher.update(instructions.as_bytes());
    hasher.update(b"\0");
    hasher.update(first_user_text.as_bytes());
    let digest = hex::encode(hasher.finalize());
    Some(format!(
        "{}-{}-{}-{}-{}",
        &digest[0..8],
        &digest[8..12],
        &digest[12..16],
        &digest[16..20],
        &digest[20..32]
    ))
}

fn first_user_text(input: &[Value]) -> Cow<'_, str> {
    let mut parts = input
        .iter()
        .find(|item| item.get("role").and_then(Value::as_str) == Some("user"))
        .into_iter()
        .flat_map(message_text_parts)
        .peekable();
    let first = parts.next().unwrap_or_default();
    if parts.peek().is_none() {
        Cow::Borrowed(first)
    } else {
        Cow::Owned(std::iter::once(first).chain(parts).collect())
    }
}

/// 同时接受简写字符串与 Responses 文本块，忽略图片等非文本部分。
pub(crate) fn message_text_parts(item: &Value) -> impl Iterator<Item = &str> + Clone {
    let content = &item["content"];
    content.as_str().into_iter().chain(
        content
            .as_array()
            .into_iter()
            .flatten()
            .filter(|part| part.get("type").and_then(Value::as_str) == Some("input_text"))
            .filter_map(|part| part.get("text").and_then(Value::as_str)),
    )
}

fn normalize_conversation_anchor_text(text: &str) -> &str {
    let mut rest = text.trim_start();
    // 只比较标签，避免连续提醒为每个后缀重复复制和转换整段用户文本
    while rest
        .get(..LEADING_SYSTEM_REMINDER_OPEN.len())
        .is_some_and(|tag| tag.eq_ignore_ascii_case(LEADING_SYSTEM_REMINDER_OPEN))
    {
        let Some(close_start) = rest
            .as_bytes()
            .windows(LEADING_SYSTEM_REMINDER_CLOSE.len())
            .position(|tag| tag.eq_ignore_ascii_case(LEADING_SYSTEM_REMINDER_CLOSE.as_bytes()))
        else {
            break;
        };
        rest = rest[close_start + LEADING_SYSTEM_REMINDER_CLOSE.len()..].trim_start();
    }
    rest
}

/// 明确换号时，同步清除请求头与正文中的原账号路由 token
fn clear_request_turn_state(request: &mut CodexResponsesRequest) {
    request.turn_state = None;
    request.passthrough_headers.remove("x-codex-turn-state");
    for key in TURN_STATE_KEYS {
        request.body_mut().remove(*key);
    }
    if let Some(Value::Object(metadata)) = request.body_mut().get_mut("client_metadata") {
        for key in TURN_STATE_KEYS {
            metadata.remove(*key);
        }
    }
}

/// 把客户端正文收敛到当前 lease 的账号身份边界
///
/// 真实 account ID 由随后构造的 `CodexRequestContext` 注入请求头；installation ID
/// 按 Core 调用路径写入 `client_metadata["x-codex-installation-id"]`，并替换原有兼容字段
/// 绝不接受客户端提供的认证 token、cookie 或账号身份
/// 保留完整 input 供历史匹配，换号时的推理过滤只在出站投影上执行
pub(crate) fn scope_request_to_account(
    request: &mut CodexResponsesRequest,
    installation_id: &str,
    account_scope: RequestAccountScope,
    guardian: Option<CodexGuardianRole>,
) {
    // 全量请求缺少续接归属并不表示换号，客户端回传的轮次 token 不依赖本地缓存
    request.account_switched = account_scope == RequestAccountScope::Different;
    if request.account_switched {
        clear_request_turn_state(request);
        clear_cross_account_client_context(request);
    }
    let reset_account_state = !account_scope.can_reuse_account_state();
    let turn_metadata = request
        .turn_metadata
        .as_deref()
        .and_then(|metadata| scope_turn_metadata(metadata, installation_id, account_scope));
    let client_metadata_turn_metadata = metadata_string(request, "x-codex-turn-metadata")
        .and_then(|metadata| scope_turn_metadata(&metadata, installation_id, account_scope));

    if reset_account_state {
        request.passthrough_headers.remove("x-codex-turn-metadata");
        for key in CROSS_ACCOUNT_IDENTITY_KEYS
            .iter()
            .chain(ACCOUNT_BOUND_STATE_KEYS)
        {
            request.body_mut().remove(*key);
        }
    } else {
        // 同账号的透传 turn metadata 也会覆盖重建的请求头，安装身份须同步改写
        for (name, value) in &mut request.passthrough_headers {
            if name == "x-codex-turn-metadata"
                && let Ok(raw) = value.to_str()
                && let Some(scoped) = scope_turn_metadata(raw, installation_id, account_scope)
                && let Ok(scoped) = HeaderValue::from_str(&scoped)
            {
                *value = scoped;
            }
        }
    }

    for key in INSTALLATION_ID_KEYS {
        request.replace_existing_identity_field(key, Some(installation_id));
    }
    for key in TURN_METADATA_KEYS {
        let scoped = request
            .body()
            .get(*key)
            .and_then(Value::as_str)
            .and_then(|value| scope_turn_metadata(value, installation_id, account_scope));
        replace_existing_body_string(request, key, scoped.as_deref());
    }

    let client_metadata = request
        .client_metadata()
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let scoped = match client_metadata {
        Value::Object(mut metadata) => {
            let scoped_turn_metadata = ["turnMetadata", "turn_metadata", "x-codex-turn-metadata"]
                .map(|key| {
                    (
                        key,
                        metadata.get(key).and_then(Value::as_str).and_then(|value| {
                            scope_turn_metadata(value, installation_id, account_scope)
                        }),
                    )
                });
            if reset_account_state {
                for key in CROSS_ACCOUNT_IDENTITY_KEYS
                    .iter()
                    .chain(ACCOUNT_BOUND_STATE_KEYS)
                {
                    metadata.remove(*key);
                }
                // Guardian 顶层父引用指向原账号的响应；turn metadata 内的同名
                // 扩展只是客户端关联信息，不能加入各层共用的清理名单
                metadata.remove("parent_response_id");
            }
            // Guardian 专用采样客户端自行构建 metadata，不补充缺失的安装字段
            if !guardian.is_some_and(CodexGuardianRole::uses_sampler_transport)
                || metadata.contains_key("x-codex-installation-id")
            {
                metadata.insert(
                    "x-codex-installation-id".to_owned(),
                    Value::String(installation_id.to_owned()),
                );
            }
            replace_existing_metadata_field(
                &mut metadata,
                "installation_id",
                Some(installation_id),
            );
            replace_existing_metadata_field(&mut metadata, "installationId", Some(installation_id));
            replace_metadata_field(
                &mut metadata,
                "x-codex-turn-metadata",
                client_metadata_turn_metadata.as_deref(),
            );
            for (key, value) in scoped_turn_metadata {
                replace_existing_metadata_field(&mut metadata, key, value.as_deref());
            }
            (!metadata.is_empty()).then_some(Value::Object(metadata))
        }
        value => Some(value),
    };
    request.set_client_metadata(scoped);

    request.turn_metadata = turn_metadata;
}

fn clear_cross_account_client_context(request: &mut CodexResponsesRequest) {
    // 会话标识随后按当前账号映射，跨账号追踪与客户端状态仍只在换号本次清理
    request
        .passthrough_headers
        .retain(|name, _| !CROSS_ACCOUNT_CLIENT_HEADERS.contains(&name.as_str()));
    clear_cross_account_client_metadata(request.body_mut());
    if let Some(raw) = &mut request.turn_metadata {
        clear_cross_account_turn_metadata(raw);
    }
}

fn clear_cross_account_client_metadata(metadata: &mut Map<String, Value>) -> bool {
    let original_len = metadata.len();
    metadata.retain(|key, _| {
        let name = key.strip_prefix("ws_request_header_").unwrap_or(key);
        key != "ws_request_header_oai_client_session"
            && !CROSS_ACCOUNT_CLIENT_HEADERS.contains(&name)
    });
    let mut changed = metadata.len() != original_len;
    // 只处理协议 metadata 容器，业务输入和工具结果保持原始内容
    for key in TURN_METADATA_KEYS
        .iter()
        .copied()
        .chain(["client_metadata"])
    {
        match metadata.get_mut(key) {
            Some(Value::Object(value)) => changed |= clear_cross_account_client_metadata(value),
            Some(Value::String(raw)) => changed |= clear_cross_account_turn_metadata(raw),
            _ => {}
        }
    }
    changed
}

fn clear_cross_account_turn_metadata(raw: &mut String) -> bool {
    let Ok(Value::Object(mut metadata)) = serde_json::from_str(raw) else {
        return false;
    };
    if clear_cross_account_client_metadata(&mut metadata)
        && let Some(encoded) = serialize_ascii_turn_metadata(&Value::Object(metadata))
    {
        *raw = encoded;
        return true;
    }
    false
}

fn metadata_string(request: &CodexResponsesRequest, key: &str) -> Option<String> {
    request
        .client_metadata()?
        .as_object()?
        .get(key)?
        .as_str()
        .map(ToOwned::to_owned)
}

pub(crate) fn serialize_ascii_turn_metadata(value: &Value) -> Option<String> {
    let mut bytes = Vec::new();
    value
        .serialize(&mut serde_json::Serializer::with_formatter(
            &mut bytes,
            AsciiTurnMetadataFormatter,
        ))
        .ok()?;
    String::from_utf8(bytes).ok()
}

pub(crate) fn scope_turn_metadata(
    raw: &str,
    installation_id: &str,
    account_scope: RequestAccountScope,
) -> Option<String> {
    let reset_account_state = !account_scope.can_reuse_account_state();
    let Ok(Value::Object(mut metadata)) = serde_json::from_str::<Value>(raw) else {
        return (!reset_account_state).then(|| raw.to_owned());
    };
    let mut changed = false;
    if account_scope == RequestAccountScope::Different {
        for key in TURN_STATE_KEYS {
            changed |= metadata.remove(*key).is_some();
        }
    }
    if reset_account_state {
        for key in CROSS_ACCOUNT_IDENTITY_KEYS
            .iter()
            .chain(ACCOUNT_BOUND_STATE_KEYS)
            .chain(TURN_METADATA_KEYS)
        {
            changed |= metadata.remove(*key).is_some();
        }
    }
    if raw.is_ascii()
        && !reset_account_state
        && !changed
        && !INSTALLATION_ID_KEYS
            .iter()
            .any(|key| metadata.contains_key(*key))
    {
        return Some(raw.to_owned());
    }
    for key in INSTALLATION_ID_KEYS {
        if metadata.contains_key(*key) {
            metadata.insert((*key).to_owned(), Value::String(installation_id.to_owned()));
        }
    }
    // Codex 的 turn metadata 同时承载于 HTTP header 与 WS client_metadata
    // 改写安装 ID 后仍须保持官方 to_ascii_json_string 的编码合同；普通
    // to_string 会把中文工作区路径还原成 UTF-8，触发上游 WS metadata 后 Close 1000
    serialize_ascii_turn_metadata(&Value::Object(metadata))
}

struct AsciiTurnMetadataFormatter;

impl serde_json::ser::Formatter for AsciiTurnMetadataFormatter {
    fn write_string_fragment<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        fragment: &str,
    ) -> io::Result<()> {
        let mut start = 0;
        for (index, ch) in fragment.char_indices() {
            if ch.is_ascii() {
                continue;
            }
            writer.write_all(&fragment.as_bytes()[start..index])?;
            for unit in ch.encode_utf16(&mut [0; 2]) {
                write!(writer, "\\u{unit:04x}")?;
            }
            start = index + ch.len_utf8();
        }
        writer.write_all(&fragment.as_bytes()[start..])
    }
}

fn replace_existing_body_string(
    request: &mut CodexResponsesRequest,
    key: &str,
    value: Option<&str>,
) {
    if request.body().get(key).is_some_and(Value::is_string)
        && let Some(value) = value
    {
        request
            .body_mut()
            .insert(key.to_owned(), Value::String(value.to_owned()));
    }
}

fn replace_existing_metadata_field(
    metadata: &mut Map<String, Value>,
    key: &str,
    value: Option<&str>,
) {
    if metadata.contains_key(key)
        && let Some(value) = value
    {
        metadata.insert(key.to_owned(), Value::String(value.to_owned()));
    }
}

fn replace_metadata_field(metadata: &mut Map<String, Value>, key: &str, value: Option<&str>) {
    if let Some(value) = value
        && metadata.get(key).is_none_or(Value::is_string)
    {
        metadata.insert(key.to_owned(), Value::String(value.to_owned()));
    }
}

// 迁移契约是 header-authoritative:连接边界解析出的协议上下文(官方请求头)
// 优先;body 顶层别名只在 header 缺失时兜底(例如 WebSocket 帧无法逐轮携带
// 请求头的场景)
fn apply_protocol_context(request: &mut CodexResponsesRequest, context: &Map<String, Value>) {
    request.guardian_role = gateway_protocol::openai::codex_guardian_role(request.body(), context);
    request.passthrough_headers = decode_passthrough_headers(context);
    request.websocket_frame = context
        .get(gateway_protocol::openai::WEBSOCKET_FRAME_CONTEXT_KEY)
        .and_then(Value::as_bool)
        == Some(true);
    request.turn_metadata =
        context_string(context, "turn_metadata").or_else(|| request.turn_metadata.take());
    request.version = context_string(context, "version").or_else(|| request.version.take());
    request.codex_window_id =
        context_string(context, "codex_window_id").or_else(|| request.codex_window_id.take());
    request.downstream_websocket_connection_id =
        context_string(context, "downstream_websocket_connection_id")
            .or_else(|| request.downstream_websocket_connection_id.take());
    if request.downstream_websocket_connection_id.is_some() && request.turn_state.is_some() {
        // 当前帧的路由状态优先于握手值，原始握手头也不能覆盖出站投影
        request.passthrough_headers.remove("x-codex-turn-state");
    } else if let Some(state) = context_string(context, "turn_state") {
        request.turn_state = Some(state);
    }
    request.parent_thread_id =
        context_string(context, "parent_thread_id").or_else(|| request.parent_thread_id.take());
    request.client_conversation_id =
        client_conversation_id(request.body(), context).map(str::to_owned);
    request.client_session_id = gateway_protocol::openai::codex_session_id(request.body(), context);
    request.client_account_follow_only =
        crate::request_identity::follows_session_with_headers(request.body(), context, &[]);
    request.client_account_session_id =
        gateway_protocol::openai::codex_account_session_id(request.body(), context);
    request.client_thread_id = gateway_protocol::openai::codex_thread_id(request.body(), context);
    request.client_request_id =
        context_string(context, "client_request_id").or_else(|| request.client_request_id.take());
    request.responses_lite =
        context_string(context, "responses_lite").or_else(|| request.responses_lite.take());
    request.memgen_request =
        context_string(context, "memgen_request").or_else(|| request.memgen_request.take());
    match context.get("use_websocket").and_then(Value::as_bool) {
        Some(true) => {
            request.use_websocket = true;
            request.force_http_sse = false;
        }
        Some(false) => {
            request.use_websocket = false;
            request.force_http_sse = true;
        }
        None => {}
    }
}

pub(crate) fn decode_passthrough_headers(context: &Map<String, Value>) -> HeaderMap {
    let mut headers = HeaderMap::new();
    let Some(entries) = context
        .get(PASSTHROUGH_HEADERS_CONTEXT_KEY)
        .and_then(Value::as_array)
    else {
        return headers;
    };

    for entry in entries {
        let Some(entry) = entry.as_array().filter(|entry| entry.len() == 2) else {
            continue;
        };
        let Some(name) = entry.first().and_then(Value::as_str) else {
            continue;
        };
        let Ok(name) = HeaderName::from_bytes(name.as_bytes()) else {
            continue;
        };
        if is_transport_managed_request_header(name.as_str())
            || is_managed_identity_header(name.as_str())
            || is_non_codex_request_header(name.as_str())
        {
            continue;
        }
        let Some(encoded) = entry.get(1).and_then(Value::as_str) else {
            continue;
        };
        let Ok(bytes) = STANDARD.decode(encoded) else {
            continue;
        };
        let Ok(value) = HeaderValue::from_bytes(&bytes) else {
            continue;
        };
        headers.append(name, value);
    }
    headers
}

pub(crate) fn client_conversation_id<'a>(
    body: &'a Map<String, Value>,
    context: &'a Map<String, Value>,
) -> Option<&'a str> {
    context
        .get("conversation_id")
        .and_then(Value::as_str)
        .or_else(|| body.get("conversation_id").and_then(Value::as_str))
        .or_else(|| gateway_protocol::request::prompt_cache_key(body))
}

fn context_string(context: &Map<String, Value>, field: &str) -> Option<String> {
    context
        .get(field)
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
}
