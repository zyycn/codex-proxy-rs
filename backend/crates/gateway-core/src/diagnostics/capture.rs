//! 诊断内容的统一筛选边界
//! 未知键名与值只保留有界结构和摘要

use std::io::{self, Write};

use serde::Serialize;
use serde_json::ser::{CompactFormatter, Formatter};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

const STRING_SCAN_BYTES: usize = 1024;

/// 原始字节的长度与 SHA-256，不复制或保留正文
#[must_use]
pub fn body_fingerprint(bytes: &[u8]) -> Value {
    json!({"bytes": bytes.len(), "sha256": fingerprint_hex(bytes)})
}

/// 将原始 response ID 投影为客户端作用域的不可逆关联值
#[must_use]
pub fn response_id_hash(response_id: &[u8], client_api_key_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"codex-previous-response-observation-v1\0");
    hasher.update(client_api_key_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(response_id);
    digest_hex(&hasher.finalize())
}

fn fingerprint_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest_hex(&digest)
}

fn digest_hex(digest: &[u8]) -> String {
    digest
        .iter()
        .flat_map(|byte| {
            let alphabet = b"0123456789abcdef";
            [
                char::from(alphabet[usize::from(byte >> 4)]),
                char::from(alphabet[usize::from(byte & 15)]),
            ]
        })
        .collect()
}

/// 逐段累积同一份序列化结果，可同时供整体和局部指纹使用
#[derive(Clone, Default)]
pub struct JsonFingerprint {
    digest: Sha256,
    bytes: usize,
    failed: bool,
}

impl JsonFingerprint {
    pub fn update(&mut self, bytes: &[u8]) {
        self.digest.update(bytes);
        self.bytes = self.bytes.saturating_add(bytes.len());
    }

    /// 只编码一次，任何序列化失败都会使本次写入涉及的所有摘要失效
    pub fn write_json<const N: usize>(value: &Value, targets: [Option<&mut Self>; N]) {
        struct Writers<'a, const N: usize>([Option<&'a mut JsonFingerprint>; N]);

        impl<const N: usize> Write for Writers<'_, N> {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                for target in self.0.iter_mut().flatten() {
                    target.update(bytes);
                }
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut writers = Writers(targets);
        if write_compact_value(&mut writers, value).is_err() {
            for target in writers.0.into_iter().flatten() {
                target.failed = true;
            }
        }
    }

    #[must_use]
    pub fn finish(self) -> Value {
        if self.failed {
            return json!({"omitted": true, "reason": "fingerprint_serialization_failed"});
        }
        json!({"bytes": self.bytes, "sha256": digest_hex(&self.digest.finalize())})
    }
}

fn write_long_string(writer: &mut impl Write, text: &str) -> io::Result<()> {
    // 在开引号后写入已确认无需转义的前缀，余下部分仍由 serde_json 编码
    struct Prefix<'a>(&'a str);

    impl Formatter for Prefix<'_> {
        fn begin_string<W: Write + ?Sized>(&mut self, writer: &mut W) -> io::Result<()> {
            CompactFormatter.begin_string(writer)?;
            CompactFormatter.write_string_fragment(writer, self.0)
        }
    }

    // 块内无短路分支，便于编译器向量化，切分时保留跨块的 UTF-8 字符
    let first_escape_block = text.as_bytes().chunks(STRING_SCAN_BYTES).position(|chunk| {
        chunk.iter().fold(0_u8, |flags, &byte| {
            flags | u8::from((byte < 0x20) | (byte == b'"') | (byte == b'\\'))
        }) != 0
    });
    let offset = first_escape_block.map_or(text.len(), |index| {
        text.floor_char_boundary(index * STRING_SCAN_BYTES)
    });
    let (prefix, rest) = text.split_at(offset);
    let mut serializer = serde_json::Serializer::with_formatter(writer, Prefix(prefix));
    rest.serialize(&mut serializer).map_err(io::Error::from)
}

// 仅对已解析的长字符串跳过逐字节转义扫描，保持紧凑 JSON 的键序和数值表示
fn write_compact_value(writer: &mut impl Write, value: &Value) -> io::Result<()> {
    let mut format = CompactFormatter;
    match value {
        Value::String(text) if text.len() >= STRING_SCAN_BYTES => write_long_string(writer, text),
        Value::Array(items) => {
            format.begin_array(writer)?;
            for (index, item) in items.iter().enumerate() {
                format.begin_array_value(writer, index == 0)?;
                write_compact_value(writer, item)?;
                format.end_array_value(writer)?;
            }
            format.end_array(writer)
        }
        Value::Object(fields) => {
            format.begin_object(writer)?;
            for (index, (key, field)) in fields.iter().enumerate() {
                format.begin_object_key(writer, index == 0)?;
                serde_json::to_writer(&mut *writer, key)?;
                format.end_object_key(writer)?;
                format.begin_object_value(writer)?;
                write_compact_value(writer, field)?;
                format.end_object_value(writer)?;
            }
            format.end_object(writer)
        }
        _ => Ok(serde_json::to_writer(writer, value)?),
    }
}

/// 从已解析对象流式计算 JSON 指纹，不复制或保留序列化正文
#[must_use]
pub fn json_fingerprint(value: &Value) -> Value {
    let mut writer = JsonFingerprint::default();
    JsonFingerprint::write_json(value, [Some(&mut writer)]);
    writer.finish()
}

/// 仅保留有限协议骨架；任意 JSON（包括 headers 和 metadata）不能声明自己可信
#[must_use]
pub fn diagnostic_json(value: &Value) -> Value {
    capture(value, "", Context::Protocol, 0, &mut 96)
}

/// 只有 transport 的上游 metadata / error 帧顶层才是受控头部边界
pub(super) fn diagnostic_event_json(value: &Value, stage: &str) -> Value {
    let context = if stage == "upstream.event"
        && value.get("headers").is_some_and(Value::is_object)
        && matches!(
            value.get("type").and_then(Value::as_str),
            Some("response.metadata" | "codex.response.metadata" | "error")
        ) {
        Context::UpstreamEvent
    } else {
        Context::Protocol
    };
    capture(value, "", context, 0, &mut 96)
}

#[derive(Clone, Copy)]
enum Context {
    Protocol,
    UpstreamEvent,
    Opaque,
    Headers,
    HeaderValue,
}

fn capture(value: &Value, key: &str, context: Context, depth: usize, budget: &mut usize) -> Value {
    if *budget == 0 || depth > 6 {
        return json!({"omitted": true});
    }
    *budget -= 1;
    let key = key.to_ascii_lowercase();
    if secret_key(&key) {
        return Value::String("<redacted>".to_owned());
    }
    match value {
        Value::Object(object) => {
            let mut result = Map::new();
            for (name, value) in object.iter().take(48) {
                if *budget == 0 {
                    break;
                }
                let (captured_name, child_context) = field(context, name);
                result.insert(
                    captured_name,
                    capture(value, name, child_context, depth + 1, budget),
                );
            }
            if result.len() < object.len() {
                result.insert(
                    "_omittedFields".to_owned(),
                    json!(object.len() - result.len()),
                );
            }
            Value::Object(result)
        }
        Value::Array(items) => json!({
            "length": items.len(),
            "sample": items.iter().take(4)
                .map(|item| {
                    // 受控头值只接受一层字符串数组；畸形嵌套不能继承头部放行规则
                    let context = if matches!(context, Context::HeaderValue) && !item.is_string() {
                        Context::Opaque
                    } else {
                        context
                    };
                    capture(item, key.as_str(), context, depth + 1, budget)
                })
                .collect::<Vec<_>>()
        }),
        Value::String(text)
            if matches!(context, Context::HeaderValue) && safe_header(&key)
                || matches!(context, Context::Protocol | Context::UpstreamEvent)
                    && protocol_value(&key, text) =>
        {
            Value::String(bounded(text, 256))
        }
        Value::String(text) => body_fingerprint(text.as_bytes()),
        Value::Number(number)
            if matches!(context, Context::Protocol)
                && key == "status"
                && number
                    .as_u64()
                    .is_some_and(|status| (100..=599).contains(&status)) =>
        {
            value.clone()
        }
        other => body_fingerprint(other.to_string().as_bytes()),
    }
}

fn field(context: Context, name: &str) -> (String, Context) {
    let child = match (context, name) {
        (Context::UpstreamEvent, "headers") => Some(Context::Headers),
        (Context::Headers, _) if safe_header(&name.to_ascii_lowercase()) => {
            Some(Context::HeaderValue)
        }
        (
            Context::Protocol | Context::UpstreamEvent,
            "response" | "error" | "input" | "output" | "item" | "part" | "content" | "type"
            | "role" | "status",
        ) => Some(Context::Protocol),
        (
            Context::Protocol | Context::UpstreamEvent,
            "id" | "model" | "message" | "text" | "delta" | "code" | "metadata" | "headers",
        ) => Some(Context::Opaque),
        _ => None,
    };
    match child {
        Some(context) => (name.to_owned(), context),
        None => (
            format!("field_{}", fingerprint_hex(name.as_bytes())),
            Context::Opaque,
        ),
    }
}

fn protocol_value(key: &str, value: &str) -> bool {
    match key {
        "type" => {
            known_event_type(value)
                || matches!(
                    value,
                    "message"
                        | "function_call"
                        | "function_call_output"
                        | "reasoning"
                        | "input_text"
                        | "output_text"
                        | "input_image"
                        | "refusal"
                )
        }
        "role" => matches!(
            value,
            "system" | "developer" | "user" | "assistant" | "tool"
        ),
        "status" => matches!(value, "in_progress" | "completed" | "incomplete" | "failed"),
        _ => false,
    }
}

/// 请求/响应头保持多值；安全 trace ID 原样保存，未知值只保存摘要
#[must_use]
pub fn diagnostic_headers<'a>(headers: impl IntoIterator<Item = (&'a str, &'a str)>) -> Value {
    let mut result = Map::new();
    for (name, value) in headers.into_iter().take(64) {
        let name = bounded(&name.to_ascii_lowercase(), 96);
        let value = if secret_key(&name) {
            Value::String("<redacted>".to_owned())
        } else if safe_header(&name) {
            Value::String(bounded(value, 256))
        } else {
            body_fingerprint(value.as_bytes())
        };
        let values = result
            .entry(name)
            .or_insert_with(|| Value::Array(Vec::new()));
        if let Value::Array(values) = values {
            values.push(value);
        }
    }
    Value::Object(result)
}

fn secret_key(key: &str) -> bool {
    key.contains("authorization")
        || key.contains("cookie")
        || key.contains("api_key")
        || key.contains("api-key")
        || key.contains("token") && !key.ends_with("tokens")
        || key.contains("password")
        || key.contains("secret")
        || key.contains("attestation")
        || matches!(key, "x-oai-is" | "x-oai-is-update")
}

fn safe_header(key: &str) -> bool {
    matches!(
        key,
        "x-oai-request-id"
            | "x-client-request-id"
            | "x-request-id"
            | "request-id"
            | "openai-request-id"
            | "x-openai-request-id"
            | "cf-ray"
            | "traceparent"
            | "tracestate"
            | "content-type"
            | "content-length"
            | "content-encoding"
            | "retry-after"
            | "openai-processing-ms"
            | "x-processing-ms"
            | "date"
            | "server"
            | "sec-websocket-extensions"
            | "x-codex-allowed"
            | "x-codex-limit-reached"
            | "x-codex-active-limit"
            | "x-models-etag"
    )
}

pub(super) fn bounded(value: &str, limit: usize) -> String {
    value
        .chars()
        .take(limit)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

pub(super) fn diagnostic_event_type(value: &str) -> Value {
    if known_event_type(value) {
        Value::String(value.to_owned())
    } else {
        body_fingerprint(value.as_bytes())
    }
}

/// 这里只决定诊断可明文展示的阶段，不校验协议；未知事件仍采集摘要，不能按字符形状放行
pub(super) fn known_event_type(value: &str) -> bool {
    matches!(
        value,
        "error"
            | "response.create"
            | "response.created"
            | "response.in_progress"
            | "response.completed"
            | "response.failed"
            | "response.incomplete"
            | "response.metadata"
            | "codex.response.metadata"
            | "codex.rate_limits"
            | "response.output_item.added"
            | "response.output_item.done"
            | "response.content_part.added"
            | "response.content_part.done"
            | "response.output_text.delta"
            | "response.output_text.done"
            | "response.function_call_arguments.delta"
            | "response.function_call_arguments.done"
            | "response.reasoning_summary_text.delta"
            | "response.reasoning_summary_text.done"
            | "response.reasoning_text.delta"
            | "response.reasoning_text.done"
    )
}
