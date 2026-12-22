//! 按 Client Key 稳定映射出站会话标识，后台请求和 Live 使用账号安装身份

use bytes::Bytes;
use gateway_core::policy::ClientApiKeyId;
use gateway_protocol::openai::CodexGuardianRole;
use reqwest::header::{HeaderMap, HeaderValue};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use super::request::serialize_ascii_turn_metadata;
use crate::automatic_context::{locate_contexts, rewrite_git_context};

/// 模型会话按 Client Key 隔离；无调用方的后台请求及固定账号的 Live 沿用安装身份
#[derive(Clone, Copy)]
pub(super) enum CorrelationScope<'a> {
    ClientKey(&'a ClientApiKeyId),
    AccountInstallation(&'a str),
}

impl<'a> CorrelationScope<'a> {
    pub(super) fn for_request(
        client_api_key_id: Option<&'a ClientApiKeyId>,
        installation_id: Option<&'a str>,
    ) -> Option<Self> {
        client_api_key_id
            .map(Self::ClientKey)
            .or_else(|| installation_id.map(Self::AccountInstallation))
    }
}

// 轮次及父子轮次引用保留客户端原值，避免改变官方轮次身份与 UUIDv7 语义
const ID_FIELDS: &[&str] = &[
    "session_id",
    "thread_id",
    "window_id",
    "context_window_id",
    "parent_thread_id",
    "guardian_classifier_source_thread_id",
    "prediction_source_thread_id",
    "forked_from_thread_id",
    "conversation_id",
    "x-codex-window-id",
    "x-codex-parent-thread-id",
    "x-client-request-id",
    "codexWindowId",
    "parentThreadId",
];
const METADATA_FIELDS: &[&str] = &["turnMetadata", "turn_metadata", "x-codex-turn-metadata"];
// Live 的 x-session-id 与 voice-session-id 是业务会话引用，必须原样传递
const ID_HEADERS: &[&str] = &[
    "session-id",
    "thread-id",
    "x-codex-window-id",
    "x-codex-parent-thread-id",
    "x-client-request-id",
];

fn scoped_id(scope: CorrelationScope<'_>, original: &str) -> String {
    let mut digest = Sha256::new();
    // 出站保留的关联标识与缓存键跟随调用方，后台请求保留账号域
    match scope {
        CorrelationScope::ClientKey(key) => {
            digest.update(b"codex-client-key-correlation-v1\0");
            digest.update(key.as_str().as_bytes());
        }
        CorrelationScope::AccountInstallation(installation_id) => {
            digest.update(b"codex-account-correlation-v1\0");
            digest.update(installation_id.as_bytes());
        }
    }
    digest.update(b"\0");
    digest.update(original.as_bytes());
    let hash = digest.finalize();
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&hash[..16]);
    if let Some(id) = uuid::Uuid::parse_str(original).ok().filter(|id| {
        id.get_version() == Some(uuid::Version::SortRand)
            && id.get_variant() == uuid::Variant::RFC4122
    }) {
        // 官方线程与会话使用 UUIDv7；保留毫秒时间，仅按作用域映射随机部分
        bytes[..6].copy_from_slice(&id.as_bytes()[..6]);
        bytes[6] = (bytes[6] & 0x0f) | 0x70;
    } else {
        // 自定义缓存键及非 v7 标识沿用稳定映射，不为它们补造创建时间
        bytes[6] = (bytes[6] & 0x0f) | 0x40;
    }
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    uuid::Uuid::from_bytes(bytes).to_string()
}

fn scoped_field_id(scope: CorrelationScope<'_>, field: &str, original: &str) -> String {
    // context_window_id 是独立标识，仅官方复合窗口字段引用 thread_id
    if matches!(
        field,
        "window_id" | "x-codex-window-id" | "codexWindowId" | "windowId"
    ) && let Some((thread_id, number)) = original.split_once(':')
        && uuid::Uuid::parse_str(thread_id).is_ok()
        && number
            .parse::<u64>()
            .is_ok_and(|value| value.to_string() == number)
    {
        return format!("{}:{number}", scoped_id(scope, thread_id));
    }
    scoped_id(scope, original)
}

/// Search 的 id 是会话关联键，仅替换该值的原始字节，保留其他字段、重复键和空白
pub(super) fn scope_search_body(
    body: bytes::Bytes,
    scope: Option<CorrelationScope<'_>>,
) -> bytes::Bytes {
    #[derive(serde::Deserialize)]
    struct SearchIdentity<'a> {
        #[serde(borrow)]
        id: Option<&'a serde_json::value::RawValue>,
    }
    let Some(scope) = scope else {
        return body;
    };
    let Ok(identity) = serde_json::from_slice::<SearchIdentity<'_>>(&body) else {
        return body;
    };
    let Some(raw) = identity.id.map(serde_json::value::RawValue::get) else {
        return body;
    };
    let Ok(original) = serde_json::from_str::<String>(raw) else {
        return body;
    };
    if original.is_empty() {
        return body;
    }
    replace_body_id(&body, raw, &original, scope)
}

pub(crate) fn scope_file_thread(
    body: &Bytes,
    raw: &serde_json::value::RawValue,
    original: &str,
    key: &ClientApiKeyId,
) -> Bytes {
    replace_body_id(body, raw.get(), original, CorrelationScope::ClientKey(key))
}

fn replace_body_id(body: &[u8], raw: &str, original: &str, scope: CorrelationScope<'_>) -> Bytes {
    let replacement = format!("\"{}\"", scoped_id(scope, original));
    replace_body_fragment(body, raw, &replacement)
}

// raw 必须借用自 body，按位置替换，避免误改内容相同的其他字段
pub(crate) fn replace_body_fragment(body: &[u8], raw: &str, replacement: &str) -> Bytes {
    let offset = raw.as_ptr() as usize - body.as_ptr() as usize;
    let mut scoped = Vec::with_capacity(body.len() - raw.len() + replacement.len());
    scoped.extend_from_slice(&body[..offset]);
    scoped.extend_from_slice(replacement.as_bytes());
    scoped.extend_from_slice(&body[offset + raw.len()..]);
    scoped.into()
}

fn map_fields(
    object: &mut Map<String, Value>,
    scope: CorrelationScope<'_>,
    fields: &[&str],
) -> usize {
    let mut changed = 0;
    for key in fields {
        if let Some(Value::String(value)) = object.get_mut(*key)
            && !value.is_empty()
        {
            *value = scoped_field_id(scope, key, value);
            changed += 1;
        }
    }
    changed
}

pub(crate) fn scope_mcp_metadata(meta: &mut Map<String, Value>, key: &ClientApiKeyId) {
    let scope = CorrelationScope::ClientKey(key);
    map_fields(meta, scope, &["threadId", "sessionId", "windowId"]);
    if let Some(turn) = meta.get_mut("x-codex-turn-metadata") {
        scope_metadata(turn, scope);
    }
}

fn scope_metadata(value: &mut Value, scope: CorrelationScope<'_>) {
    match value {
        Value::Object(object) => {
            map_fields(object, scope, ID_FIELDS);
        }
        Value::String(raw) => {
            if let Ok(Value::Object(mut object)) = serde_json::from_str(raw)
                && map_fields(&mut object, scope, ID_FIELDS) > 0
                && let Some(encoded) = serialize_ascii_turn_metadata(&Value::Object(object))
            {
                *raw = encoded;
            }
        }
        _ => {}
    }
}

// 隐私规则改写过的轮次头参与 WS 连接匹配
// 仅在本地摘要里补回首包省略的标识，工作区、轮次和隐私改写结果仍须匹配
pub(super) fn switched_turn_metadata_profile(
    value: &HeaderValue,
    switch: &super::protocol::responses::AccountSwitch,
    scope: CorrelationScope<'_>,
) -> Option<String> {
    if switch.turn_ids.is_empty() {
        return None;
    }
    let mut metadata = serde_json::from_slice::<Map<String, Value>>(value.as_bytes()).ok()?;
    for (index, name, id) in &switch.turn_ids {
        if !metadata.contains_key(name) {
            let id = if id.is_empty() {
                String::new()
            } else {
                scoped_field_id(scope, name, id)
            };
            metadata.shift_insert(
                (*index).min(metadata.len()),
                name.clone(),
                Value::String(id),
            );
        }
    }
    serialize_ascii_turn_metadata(&Value::Object(metadata))
}

pub(super) fn scope_headers(headers: &mut HeaderMap, scope: Option<CorrelationScope<'_>>) {
    let Some(scope) = scope else {
        return;
    };
    for name in ID_HEADERS {
        let values: Vec<_> = headers
            .get_all(*name)
            .iter()
            .map(|value| {
                value
                    .to_str()
                    .ok()
                    .filter(|value| !value.is_empty())
                    .and_then(|value| {
                        HeaderValue::from_str(&scoped_field_id(scope, name, value)).ok()
                    })
                    .unwrap_or_else(|| value.clone())
            })
            .collect();
        headers.remove(*name);
        for value in values {
            headers.append(*name, value);
        }
    }
    let values: Vec<_> = headers
        .get_all("x-codex-turn-metadata")
        .iter()
        .map(|value| {
            let Ok(raw) = value.to_str() else {
                return value.clone();
            };
            let mut metadata = Value::String(raw.to_owned());
            scope_metadata(&mut metadata, scope);
            metadata
                .as_str()
                .and_then(|raw| HeaderValue::from_str(raw).ok())
                .unwrap_or_else(|| value.clone())
        })
        .collect();
    headers.remove("x-codex-turn-metadata");
    for value in values {
        headers.append("x-codex-turn-metadata", value);
    }
}

fn guardian_cache_key(
    metadata: &Value,
    role: CodexGuardianRole,
    cache: &str,
    scope: CorrelationScope<'_>,
) -> Option<String> {
    let (prefix, original) = cache.split_once(':')?;
    uuid::Uuid::parse_str(original).ok()?;
    let source = match (role, prefix) {
        (CodexGuardianRole::Reviewer, "guardian") => {
            metadata.get("x-codex-parent-thread-id")?.as_str()? == original
        }
        (CodexGuardianRole::Classifier, "guardian-v2") => {
            let turn: Value =
                serde_json::from_str(metadata.get("x-codex-turn-metadata")?.as_str()?).ok()?;
            turn.get("guardian_classifier_source_thread_id")?.as_str()? == original
        }
        _ => return None,
    };
    source.then(|| format!("{prefix}:{}", scoped_id(scope, original)))
}

pub(super) fn scope_request(
    body: &mut Value,
    headers: &mut HeaderMap,
    scope: Option<CorrelationScope<'_>>,
    omit_session_ids: bool,
    guardian: Option<CodexGuardianRole>,
) {
    scope_headers(headers, scope);
    let Some(scope) = scope else {
        return;
    };
    if let Some(object) = body.as_object_mut() {
        map_fields(object, scope, ID_FIELDS);
        // 官方 Guardian 的复合缓存键引用父线程；自定义键仍作为一个整体隔离
        if let Some(cache) =
            gateway_protocol::request::prompt_cache_key(object).filter(|v| !v.is_empty())
        {
            let mapped = guardian
                .and_then(|role| {
                    guardian_cache_key(object.get("client_metadata")?, role, cache, scope)
                })
                .unwrap_or_else(|| scoped_id(scope, cache));
            object.insert("prompt_cache_key".into(), Value::from(mapped));
        }
        for key in METADATA_FIELDS {
            if let Some(value) = object.get_mut(*key) {
                scope_metadata(value, scope);
            }
        }
        if let Some(Value::Object(metadata)) = object.get_mut("client_metadata") {
            map_fields(metadata, scope, ID_FIELDS);
            for key in METADATA_FIELDS {
                if let Some(value) = metadata.get_mut(*key) {
                    scope_metadata(value, scope);
                }
            }
        }
    }
    scope_git_context(body, (!omit_session_ids).then_some(scope));
}

// 只有 WS 增量续接需要先比较完整的 Git 上下文，再从待发送的尾部移除会话标识
pub(super) fn omit_git_session_ids(fields: &mut Map<String, Value>) {
    let mut body = Value::Object(std::mem::take(fields));
    scope_git_context(&mut body, None);
    if let Value::Object(restored) = body {
        *fields = restored;
    }
}

fn scope_git_context(body: &mut Value, scope: Option<CorrelationScope<'_>>) {
    // 只处理官方自动 Git 上下文的关联字段，不扫描普通用户输入和工具输出
    let Ok(targets) = locate_contexts(body, true, || Ok(())) else {
        return;
    };
    for target in targets {
        let Some(Value::String(text)) = body.pointer_mut(&target.path) else {
            continue;
        };
        if text.len() > 1024 * 1024 || !target.is_complete(text) {
            continue;
        }
        let _ = rewrite_git_context(text, 1024 * 1024, |value| {
            Ok(value.as_object_mut().map_or(0, |object| {
                if let Some(scope) = scope {
                    map_fields(object, scope, &["sessionId", "threadId"])
                } else {
                    let before = object.len();
                    object.remove("sessionId");
                    object.remove("threadId");
                    before - object.len()
                }
            }))
        });
    }
}
