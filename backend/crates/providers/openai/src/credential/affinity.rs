//! 逻辑会话账号绑定与线程传输隔离键的单向派生

use std::time::Duration;

use gateway_core::operation::{ProtocolPayload, RawJsonPayload};
use gateway_core::policy::ClientApiKeyId;
use gateway_core::provider_ports::{ProviderSessionAffinityKey, ProviderSessionAlias};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::request_identity::{account_session_with_headers, follows_session_with_headers};
use crate::transport::protocol::responses::{CodexResponsesRequest, ResponseFields};
use crate::transport::request::message_text_parts;

// 绑定失败会阻止发送，预算容纳短暂调度抖动；可丢失的策略排除记录保持独立预算
pub(crate) const SESSION_AFFINITY_TIMEOUT: Duration = Duration::from_millis(500);

const PREFERENCE_HEADERS: [&str; 2] = ["x-session-id", "x-conversation-id"];
const CLIENT_CACHE_PREFERENCE: &str = "client-cache-preference";
const CONTENT_PREFERENCE: &str = "content-preference";
const AFFINITY_KEY_HASH_LENGTH: usize = 12;

/// 一次请求派生出的账号亲和键及其结构化日志上下文
pub(crate) struct CodexSessionAffinity {
    key: ProviderSessionAffinityKey,
    turn_alias: Option<(ProviderSessionAffinityKey, ProviderSessionAlias)>,
    key_hash: String,
    anchor_source: &'static str,
    session_id: Option<String>,
    follow_only: bool,
}

impl CodexSessionAffinity {
    pub(crate) fn from_turn_alias(
        turn: ProviderSessionAffinityKey,
        alias: ProviderSessionAlias,
    ) -> Self {
        // 旧轮次可能登记在线程绑定下，统一还原为会话身份并保留原记录用于续期
        let root = alias.root_session_key.as_ref();
        let key = root.unwrap_or(&alias.session_key).clone();
        Self {
            key_hash: short_key_hash(&key),
            key,
            anchor_source: "turn-session",
            session_id: None,
            follow_only: root.is_some() || alias.follow_only,
            turn_alias: Some((turn, alias)),
        }
    }

    pub(crate) fn turn_alias(&self) -> Option<&ProviderSessionAffinityKey> {
        self.turn_alias.as_ref().map(|(key, _)| key)
    }

    pub(crate) fn alias_record(&self) -> ProviderSessionAlias {
        // 当前请求可加严跟随约束，续期仍保留轮次最初登记的身份，不能改写关联
        self.turn_alias
            .as_ref()
            .map(|(_, alias)| alias.clone())
            .unwrap_or_else(|| ProviderSessionAlias {
                session_key: self.key.clone(),
                follow_only: self.follow_only,
                root_session_key: None,
            })
    }

    pub(crate) const fn follow_only(&self) -> bool {
        self.follow_only
    }

    pub(crate) fn with_follow_only(mut self, follow_only: bool) -> Self {
        self.follow_only |= follow_only;
        self
    }

    #[must_use]
    pub(crate) const fn key(&self) -> &ProviderSessionAffinityKey {
        &self.key
    }

    #[must_use]
    pub(crate) fn key_hash(&self) -> &str {
        &self.key_hash
    }

    /// 返回可持久化的客户端作用域不透明会话关联值
    #[must_use]
    pub(crate) fn persistence_hash(&self) -> &str {
        self.key.expose_to_store()
    }

    #[must_use]
    pub(crate) const fn anchor_source(&self) -> &'static str {
        self.anchor_source
    }

    #[must_use]
    pub(crate) fn is_selection_hint(&self) -> bool {
        PREFERENCE_HEADERS.contains(&self.anchor_source) || self.is_cache_preference()
    }

    /// 不同会话可以共用缓存键或相同的开场内容
    #[must_use]
    pub(crate) fn is_cache_preference(&self) -> bool {
        matches!(
            self.anchor_source,
            CLIENT_CACHE_PREFERENCE | CONTENT_PREFERENCE
        )
    }

    #[must_use]
    pub(crate) fn anchor(&self) -> &str {
        if self.is_selection_hint() {
            return self.key_hash();
        }
        self.session_id.as_deref().unwrap_or_default()
    }

    #[must_use]
    pub(crate) fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    #[must_use]
    pub(crate) const fn session_id_present(&self) -> bool {
        self.session_id.is_some()
    }

    #[must_use]
    pub(crate) fn into_key(self) -> ProviderSessionAffinityKey {
        self.key
    }
}

pub(crate) fn derive_codex_session_affinity(
    request: &CodexResponsesRequest,
    client_api_key_id: &ClientApiKeyId,
) -> Option<CodexSessionAffinity> {
    root_session_affinity(
        request.client_account_session_id.as_deref(),
        client_api_key_id,
    )
    .map(|affinity| affinity.with_follow_only(request.client_account_follow_only))
}

pub(crate) fn root_session_affinity(
    session_id: Option<&str>,
    client_api_key_id: &ClientApiKeyId,
) -> Option<CodexSessionAffinity> {
    let session_id = non_empty(session_id)?;
    session_affinity(
        "root-session",
        session_id,
        Some(session_id),
        client_api_key_id,
    )
}

/// Messages 的会话只参与账号绑定，不解释为 OpenAI 轮次或原生续接身份
pub(crate) fn derive_messages_session_affinity(
    payload: &ProtocolPayload,
    headers: &[gateway_core::engine::middleware::MiddlewareHeader],
    client_api_key_id: &ClientApiKeyId,
) -> Option<CodexSessionAffinity> {
    if payload.protocol() != gateway_protocol::anthropic::ANTHROPIC_PROTOCOL {
        return None;
    }
    let passthrough = crate::transport::request::decode_passthrough_headers(payload.context());
    let header = headers
        .iter()
        .find(|header| {
            header
                .name()
                .eq_ignore_ascii_case("x-claude-code-session-id")
        })
        .map(|header| std::str::from_utf8(header.value()).ok())
        .unwrap_or_else(|| {
            passthrough
                .get("x-claude-code-session-id")
                .and_then(|value| value.to_str().ok())
        });
    let session = gateway_protocol::anthropic::claude_session_id(payload.body(), header)?;
    session_affinity(
        "claude-session",
        &session,
        Some(&session),
        client_api_key_id,
    )
}

/// Chat 在协议转换前选号，只读取入站会话头和选号提示
pub(crate) fn derive_chat_session_affinity(
    context: &Map<String, Value>,
    client_key: &ClientApiKeyId,
    allow_preference: bool,
) -> Option<CodexSessionAffinity> {
    let session = session_affinity_with_headers(&Map::new(), context, &[], client_key);
    if session.is_some() || !allow_preference {
        return session;
    }
    let headers = crate::transport::request::decode_passthrough_headers(context);
    derive_header_preference(&headers, client_key)
}

/// 按头名隔离选号提示，避免相同的值与其他来源或原生 Codex 会话共用绑定
fn derive_header_preference(
    headers: &reqwest::header::HeaderMap,
    client_key: &ClientApiKeyId,
) -> Option<CodexSessionAffinity> {
    PREFERENCE_HEADERS.into_iter().find_map(|name| {
        let id = headers
            .get_all(name)
            .iter()
            .find_map(|value| non_empty(value.to_str().ok()))?;
        session_affinity(name, id, None, client_key)
    })
}

/// 选号提示不参与原生会话、轮次关联或传输身份的派生
pub(crate) fn derive_cache_preference(
    payload: &ProtocolPayload,
    upstream_model: &str,
    client_key: &ClientApiKeyId,
) -> Option<CodexSessionAffinity> {
    let body = payload.body();
    if follows_session_with_headers(body, payload.context(), &[])
        || ResponseFields(body).previous_response_id().is_some()
    {
        return None;
    }
    let headers = crate::transport::request::decode_passthrough_headers(payload.context());
    if let Some(preference) = derive_header_preference(&headers, client_key) {
        return Some(preference);
    }
    if let Some(key) = non_empty(gateway_protocol::request::prompt_cache_key(body)) {
        return session_affinity(CLIENT_CACHE_PREFERENCE, key, None, client_key);
    }
    let mut hash = Sha256::new();
    hash_text_field(&mut hash, std::iter::once(upstream_model));
    let instructions = body
        .get("instructions")
        .and_then(Value::as_str)
        .unwrap_or_default();
    hash_text_field(&mut hash, std::iter::once(instructions));
    // 选号发生在出站规范化前，简写字符串等价于单条用户消息，system 与 developer 同属指令
    let has_user = match body.get("input")? {
        Value::String(text) => hash_text_field(&mut hash, std::iter::once(text.as_str())),
        Value::Array(items) => {
            let mut items = items.iter().peekable();
            while let Some(item) =
                items.next_if(|item| matches!(item["role"].as_str(), Some("system" | "developer")))
            {
                hash_text_field(&mut hash, message_text_parts(item));
            }
            let first_user = items.next().filter(|item| item["role"] == "user")?;
            hash_text_field(&mut hash, message_text_parts(first_user))
        }
        _ => return None,
    };
    if !has_user {
        return None;
    }
    session_affinity(
        CONTENT_PREFERENCE,
        &hex::encode(hash.finalize()),
        None,
        client_key,
    )
}

/// 长度前缀区分消息边界；同一消息的文本块按顺序流式计算，避免复制长提示词。
fn hash_text_field<'a>(hash: &mut Sha256, parts: impl Iterator<Item = &'a str> + Clone) -> bool {
    if !parts.clone().any(|part| !part.trim().is_empty()) {
        return false;
    }
    let length: usize = parts.clone().map(str::len).sum();
    hash.update((length as u64).to_be_bytes());
    for part in parts {
        hash.update(part.as_bytes());
    }
    true
}

/// 原生 JSON 端点与 Responses 共用绑定命名空间，Search id 是逻辑会话身份
pub(crate) fn derive_codex_endpoint_session_affinity(
    payload: &RawJsonPayload,
    client_api_key_id: &ClientApiKeyId,
    body_session_field: &str,
) -> Option<CodexSessionAffinity> {
    derive_endpoint_affinity_with_headers(payload, client_api_key_id, body_session_field, &[])
}

pub(crate) fn derive_endpoint_affinity_with_headers(
    payload: &RawJsonPayload,
    client_api_key_id: &ClientApiKeyId,
    body_session_field: &str,
    headers: &[gateway_core::engine::middleware::MiddlewareHeader],
) -> Option<CodexSessionAffinity> {
    let mut body = serde_json::from_slice::<Map<String, Value>>(payload.body()).unwrap_or_default();
    if let Some(session) = body.get(body_session_field).cloned() {
        body.entry("session_id").or_insert(session);
    }
    session_affinity_with_headers(&body, payload.context(), headers, client_api_key_id)
}

pub(crate) fn derive_live_session_affinity(
    request: &gateway_core::operation::ProviderHttpRequest,
    headers: &[gateway_core::engine::middleware::MiddlewareHeader],
    client_api_key_id: &ClientApiKeyId,
) -> Option<CodexSessionAffinity> {
    let mut effective = headers.to_vec();
    effective.extend(
        request
            .headers()
            .iter()
            .filter(|h| {
                !headers
                    .iter()
                    .any(|override_header| override_header.name().eq_ignore_ascii_case(h.name()))
            })
            .map(|h| {
                gateway_core::engine::middleware::MiddlewareHeader::new(h.name(), h.value().clone())
            }),
    );
    // x-session-id 是实时通话身份，不代表根对话；只消费官方发送的 session-id
    session_affinity_with_headers(&Map::new(), &Map::new(), &effective, client_api_key_id)
}

/// Skydive 会话优先消费显式会话头，缺省时按 Client Key 稳定亲和，保证预检、建连与反馈同号
pub(crate) fn derive_skydive_session_affinity(
    request: &gateway_core::operation::ProviderHttpRequest,
    headers: &[gateway_core::engine::middleware::MiddlewareHeader],
    client_api_key_id: &ClientApiKeyId,
) -> Option<CodexSessionAffinity> {
    let mut effective = headers.to_vec();
    effective.extend(
        request
            .headers()
            .iter()
            .filter(|h| {
                !headers
                    .iter()
                    .any(|override_header| override_header.name().eq_ignore_ascii_case(h.name()))
            })
            .map(|h| {
                gateway_core::engine::middleware::MiddlewareHeader::new(h.name(), h.value().clone())
            }),
    );
    if let Some(affinity) =
        session_affinity_with_headers(&Map::new(), &Map::new(), &effective, client_api_key_id)
    {
        return Some(affinity);
    }
    for name in ["voice-session-id", "x-session-id"] {
        if let Some(id) = effective
            .iter()
            .filter(|header| header.name().eq_ignore_ascii_case(name))
            .find_map(|header| non_empty(std::str::from_utf8(header.value()).ok()))
        {
            return session_affinity("skydive-voice-session", id, None, client_api_key_id);
        }
    }
    session_affinity(
        "skydive-client-key",
        client_api_key_id.as_str(),
        None,
        client_api_key_id,
    )
}

pub(crate) fn session_affinity_with_headers(
    body: &Map<String, Value>,
    context: &Map<String, Value>,
    headers: &[gateway_core::engine::middleware::MiddlewareHeader],
    client_api_key_id: &ClientApiKeyId,
) -> Option<CodexSessionAffinity> {
    let session = account_session_with_headers(body, context, headers)?;
    root_session_affinity(Some(&session), client_api_key_id).map(|affinity| {
        affinity.with_follow_only(follows_session_with_headers(body, context, headers))
    })
}

/// HTTP 降级等传输状态仍按线程隔离，不能跟随整个对话的账号绑定扩大范围
pub(crate) fn derive_codex_transport_key(
    thread_id: Option<&str>,
    conversation: Option<(&'static str, String)>,
    client_api_key_id: &ClientApiKeyId,
) -> Option<ProviderSessionAffinityKey> {
    let (source, anchor) = non_empty(thread_id)
        .map(|thread| ("thread-transport", thread.to_owned()))
        .or(conversation)?;
    session_affinity(source, &anchor, None, client_api_key_id).map(CodexSessionAffinity::into_key)
}

fn session_affinity(
    anchor_source: &'static str,
    anchor: &str,
    session_id: Option<&str>,
    client_api_key_id: &ClientApiKeyId,
) -> Option<CodexSessionAffinity> {
    let session_key = opaque_affinity_key(anchor_source, anchor)?;
    let key = opaque_affinity_key(
        "client-session",
        &format!(
            "{}\0{}",
            client_api_key_id.as_str(),
            session_key.expose_to_store()
        ),
    )?;
    let key_hash = short_key_hash(&key);
    Some(CodexSessionAffinity {
        key,
        turn_alias: None,
        key_hash,
        anchor_source,
        session_id: session_id.map(str::to_owned),
        follow_only: false,
    })
}

fn short_key_hash(key: &ProviderSessionAffinityKey) -> String {
    // 亲和键本身已经是 SHA-256；日志沿用 WebSocket 诊断的 12 位短哈希长度
    key.expose_to_store()
        .chars()
        .take(AFFINITY_KEY_HASH_LENGTH)
        .collect()
}

pub(crate) fn opaque_affinity_key(domain: &str, value: &str) -> Option<ProviderSessionAffinityKey> {
    let mut hasher = Sha256::new();
    hasher.update(b"codex-session-affinity-v1\0");
    hasher.update(domain.as_bytes());
    hasher.update(b"\0");
    hasher.update(value.as_bytes());
    ProviderSessionAffinityKey::try_new(hex::encode(hasher.finalize())).ok()
}

/// 恢复旧版 `cyber_policy` 的会话隔离键
///
/// 它只接受显式 session/conversation 或客户端明确给出的 prompt cache key，避免将
/// 请求内容哈希误当成长会话；`previous_response_id` 续写不参与该策略
pub(crate) fn derive_codex_cyber_policy_session_key(
    payload: &ProtocolPayload,
    client_api_key_id: &ClientApiKeyId,
) -> Option<ProviderSessionAffinityKey> {
    let body = payload.body();
    if ResponseFields(body).previous_response_id().is_some() {
        return None;
    }
    let session = gateway_protocol::openai::codex_session_id(body, payload.context());
    let session_id = non_empty(session.as_deref())
        .or_else(|| {
            non_empty(crate::transport::request::client_conversation_id(
                body,
                payload.context(),
            ))
        })
        .or_else(|| non_empty(gateway_protocol::request::prompt_cache_key(body)))?;
    let mut hasher = Sha256::new();
    hasher.update(b"cyber-policy-session\0");
    hasher.update(client_api_key_id.as_str().as_bytes());
    hasher.update(b"\0");
    hasher.update(session_id.as_bytes());
    ProviderSessionAffinityKey::try_new(hex::encode(hasher.finalize())).ok()
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

/// 官方 Images 的轮次 ID 与 Responses turn_id 对应，关联必须隔离客户端 API Key
pub(crate) fn derive_turn_alias(
    turn_id: &str,
    client: &ClientApiKeyId,
) -> Option<ProviderSessionAffinityKey> {
    let turn_id = non_empty(Some(turn_id))?;
    opaque_affinity_key("client-turn", &format!("{}\0{turn_id}", client.as_str()))
}
