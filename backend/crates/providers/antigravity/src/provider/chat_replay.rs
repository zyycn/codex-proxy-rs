//! 在同一 OAuth 会话的完整 Chat 历史中恢复已完成回复的 Gemini 原生签名块

use gateway_core::{account::ProviderAccount, provider_ports::ProviderSessionAffinityKey};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashSet, VecDeque},
    io::{self, Write},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

// 以序列化字节限制单轮和总驻留量，超限仅放弃回放，生成照常交付
const TURN_BYTES: usize = 256 * 1024;
const MAX_TURNS: usize = 128;
const TTL: Duration = Duration::from_secs(3600);
type Key = [u8; 32];

struct Entry {
    key: Key,
    at: Instant,
    parts: Option<Arc<[u8]>>,
}

#[derive(Default)]
pub(super) struct ReplayCache(Mutex<VecDeque<Entry>>);

impl ReplayCache {
    fn get(&self, key: Key) -> Option<Arc<[u8]>> {
        let entries = self.0.lock().ok()?;
        entries
            .iter()
            .find(|e| e.key == key && e.at.elapsed() < TTL)?
            .parts
            .clone()
    }

    fn insert(&self, key: Key, parts: Option<Vec<u8>>) {
        let Ok(mut entries) = self.0.lock() else {
            return;
        };
        let now = Instant::now();
        entries.retain(|e| now.duration_since(e.at) < TTL);
        if let Some(existing) = entries.iter_mut().find(|e| e.key == key) {
            // 相同前缀重试可能产生相同正文、不同签名，客户端回传的正文无法消除歧义
            if existing.parts.as_deref() != parts.as_deref() {
                existing.parts = None;
            }
            return;
        }
        if entries.len() == MAX_TURNS {
            entries.pop_front();
        }
        entries.push_back(Entry {
            key,
            at: now,
            parts: parts.map(Arc::from),
        });
    }
}

pub(super) struct Replay {
    cache: Arc<ReplayCache>,
    prefix: Sha256,
    parts: Vec<u8>,
    signed: bool,
    output: Output,
}

impl Replay {
    pub(super) fn new(
        cache: Arc<ReplayCache>,
        session: &ProviderSessionAffinityKey,
        account: &ProviderAccount,
        resource_origin: &str,
    ) -> Self {
        let scope = (
            session.expose_to_store(),
            account.id().as_str(),
            account.revision().get(),
            resource_origin,
        );
        Self {
            cache,
            prefix: Sha256::new_with_prefix(
                serde_json::to_vec(&scope).expect("可序列化的隔离标识"),
            ),
            parts: vec![b'['],
            signed: false,
            output: Output::default(),
        }
    }

    pub(super) fn restore(&mut self, body: &mut Map<String, Value>) {
        hash_json(&mut self.prefix, &body.get("systemInstruction"));
        let Some(contents) = body.get_mut("contents").and_then(Value::as_array_mut) else {
            return;
        };
        let mut generated_call_ids = HashSet::new();
        for content in contents {
            if content["role"] == "model"
                && let Some(projected) = content["parts"].as_array()
                && let Some(output) = Output::from_parts(projected)
                && let Some(layout) = self.cache.get(output.key(&self.prefix))
                && let Some((parts, ids)) = restore_parts(&layout, projected)
            {
                generated_call_ids.extend(ids);
                content["parts"] = parts.into();
            } else if content["role"] == "user"
                && !generated_call_ids.is_empty()
                && let Some(parts) = content["parts"].as_array_mut()
            {
                // Chat 生成的关联 ID 已用于配对，原生调用没有 ID 时结果也使用名称关联
                for part in parts {
                    if let Some(result) = part
                        .get_mut("functionResponse")
                        .and_then(Value::as_object_mut)
                        && result
                            .get("id")
                            .and_then(Value::as_str)
                            .is_some_and(|id| generated_call_ids.remove(id))
                    {
                        result.remove("id");
                    }
                }
            }
            hash_json(&mut self.prefix, content);
        }
    }

    // 普通文本只记分段字节数，工具参数由客户端回传；思考块及签名保留所在位置
    pub(super) fn observe<'a>(
        &mut self,
        response: &Value,
        mut call_ids: impl Iterator<Item = &'a Value>,
    ) -> bool {
        if response.get("error").is_some() {
            return false;
        }
        for part in response
            .pointer("/candidates/0/content/parts")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some(fields) = part.as_object() else {
                return false;
            };
            if !fields.keys().all(|key| {
                matches!(
                    key.as_str(),
                    "text" | "functionCall" | "thought" | "thoughtSignature"
                )
            }) {
                return false;
            }
            let mut layout = Map::new();
            if let Some(signature) = part.get("thoughtSignature").and_then(Value::as_str) {
                if signature.len() > TURN_BYTES {
                    return false;
                }
                layout.insert("thoughtSignature".into(), signature.into());
                self.signed |= !signature.is_empty();
            }
            if let Some(thought) = part.get("thought") {
                layout.insert("thought".into(), thought.clone());
            }
            if let Some(text) = part.get("text").and_then(Value::as_str) {
                let fragment = if part["thought"] == true {
                    if text.len() > TURN_BYTES {
                        return false;
                    }
                    Value::from(text)
                } else {
                    self.output.text.update(text.as_bytes());
                    json!(text.len())
                };
                layout.insert("text".into(), fragment);
            } else if let Some(call) = part.get("functionCall") {
                let Some(id) = call_ids.next() else {
                    return false;
                };
                let Some(call_fields) = call.as_object() else {
                    return false;
                };
                if !call_fields
                    .keys()
                    .all(|k| matches!(k.as_str(), "name" | "args" | "id"))
                    || call.get("id").is_some_and(|native| native != id)
                {
                    return false;
                }
                self.output.call(id, call);
                // 记录原生可选字段是否存在，回放时去掉 Chat 投影补出的 ID 和空参数
                let shape = call_fields
                    .keys()
                    .map(|key| (key.clone(), Value::Null))
                    .collect();
                layout.insert("functionCall".into(), Value::Object(shape));
            }
            if self.parts.len() > 1 {
                self.parts.push(b',');
            }
            if serde_json::to_writer(LimitedParts(&mut self.parts), &layout).is_err() {
                return false;
            }
        }
        call_ids.next().is_none()
    }

    pub(super) fn commit(mut self) {
        self.parts.push(b']');
        self.cache.insert(
            self.output.key(&self.prefix),
            self.signed.then_some(self.parts),
        );
    }
}

#[derive(Default)]
struct Output {
    text: Sha256,
    calls: Sha256,
}

impl Output {
    fn from_parts(parts: &[Value]) -> Option<Self> {
        let mut output = Self::default();
        for part in parts {
            if let Some(text) = part.get("text").and_then(Value::as_str) {
                output.text.update(text.as_bytes());
            } else {
                let call = part.get("functionCall")?;
                output.call(&call["id"], call);
            }
        }
        Some(output)
    }

    fn call(&mut self, id: &Value, call: &Value) {
        let empty = json!({});
        hash_json(
            &mut self.calls,
            &(id, &call["name"], call.get("args").unwrap_or(&empty)),
        );
    }

    fn key(self, prefix: &Sha256) -> Key {
        prefix
            .clone()
            .chain_update(self.text.finalize())
            .chain_update(self.calls.finalize())
            .finalize()
            .into()
    }
}

fn restore_parts(raw: &[u8], projected: &[Value]) -> Option<(Vec<Value>, Vec<String>)> {
    let text: String = projected
        .iter()
        .filter_map(|p| p.get("text")?.as_str())
        .collect();
    let mut remaining = text.as_str();
    let mut calls = projected.iter().filter_map(|p| p.get("functionCall"));
    let mut parts: Vec<Value> = serde_json::from_slice(raw).ok()?;
    let mut generated_call_ids = Vec::new();
    for part in &mut parts {
        if let Some(len) = part["text"].as_u64() {
            let (fragment, rest) = remaining.split_at_checked(usize::try_from(len).ok()?)?;
            part["text"] = fragment.into();
            remaining = rest;
        } else if let Some(shape) = part.get_mut("functionCall").and_then(Value::as_object_mut) {
            let call = calls.next()?;
            if !shape.contains_key("id") {
                generated_call_ids.push(call["id"].as_str()?.to_owned());
            }
            for (name, value) in shape {
                *value = call.get(name)?.clone();
            }
        }
    }
    (remaining.is_empty() && calls.next().is_none()).then_some((parts, generated_call_ids))
}

struct LimitedParts<'a>(&'a mut Vec<u8>);

impl Write for LimitedParts<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.0.len().saturating_add(bytes.len()) >= TURN_BYTES {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn hash_json(hash: &mut Sha256, value: &impl serde::Serialize) {
    struct Sink<'a>(&'a mut Sha256);
    impl Write for Sink<'_> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.update(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    hash.update([0]);
    serde_json::to_writer(Sink(hash), value).expect("内存摘要写入不会失败");
}
