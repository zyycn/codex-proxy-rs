//! Chat 公共请求校验、声明事实与字符串工具合同，选路前保持原文

use super::{
    ChatError,
    error::{invalid, unsupported},
};
use crate::capabilities::RequestFacts;
use serde_json::{Map, Value, json};

/// 仅解析当前协议，不构造目标平台报文
pub fn parse_request(bytes: &[u8]) -> Result<Map<String, Value>, ChatError> {
    let value: Value = serde_json::from_slice(bytes).map_err(|_| ChatError::MalformedJson)?;
    let Value::Object(body) = value else {
        return Err(ChatError::ExpectedObject);
    };
    validate_request(&body)?;
    Ok(body)
}

/// 校验各目标共同遵守的 Chat 请求合同
pub fn validate_request(body: &Map<String, Value>) -> Result<(), ChatError> {
    string(body.get("model"), "model", false)?;
    let messages = body
        .get("messages")
        .ok_or_else(|| ChatError::MissingField {
            field: "messages".into(),
        })?
        .as_array()
        .ok_or_else(|| ChatError::InvalidType {
            field: "messages".into(),
            expected: "an array",
        })?;
    let mut has_message = false;
    for (index, message) in messages.iter().enumerate() {
        let path = format!("messages[{index}]");
        let message = message.as_object().ok_or_else(|| invalid(&path))?;
        let role = string(message.get("role"), &format!("{path}.role"), false)?;
        if !matches!(role, "system" | "developer" | "user" | "assistant" | "tool") {
            return Err(unsupported(&format!("{path}.role")));
        }
        let calls = match message.get("tool_calls") {
            None | Some(Value::Null) => &[][..],
            Some(Value::Array(calls)) => calls.as_slice(),
            _ => return Err(invalid(&format!("{path}.tool_calls"))),
        };
        if role != "assistant" && !calls.is_empty() {
            return Err(invalid(&format!("{path}.tool_calls")));
        }
        let refusal = message.get("refusal").filter(|v| !v.is_null() && *v != "");
        if let Some(value) = refusal {
            if role != "assistant" {
                return Err(invalid(&format!("{path}.refusal")));
            }
            string(Some(value), &format!("{path}.refusal"), true)?;
        }
        for field in ["function_call", "audio"] {
            if message.get(field).is_some_and(|v| !v.is_null()) {
                return Err(unsupported(&format!("{path}.{field}")));
            }
        }
        if role == "tool" {
            if let Some(id) = message.get("tool_call_id").filter(|id| !id.is_null()) {
                string(Some(id), &format!("{path}.tool_call_id"), false)?;
            } else if let Some(name) = message.get("name").filter(|name| !name.is_null()) {
                string(Some(name), &format!("{path}.name"), false)?;
            }
        } else if message
            .get("tool_call_id")
            .is_some_and(|v| !v.is_null() && v != "")
        {
            return Err(invalid(&format!("{path}.tool_call_id")));
        }
        let content = message.get("content").unwrap_or(&Value::Null);
        if !empty_history_content(role, content) {
            if !content.is_string() && !content.is_array() {
                return Err(invalid(&format!("{path}.content")));
            }
            has_message = true;
            if let Some(parts) = content.as_array() {
                for (part_index, part) in parts.iter().enumerate() {
                    let part_path = format!("{path}.content[{part_index}]");
                    let kind = string(part.get("type"), &format!("{part_path}.type"), false)?;
                    match kind {
                        "text" | "input_text" | "output_text" => {
                            block_text(part.get("text"), &part_path)?;
                        }
                        "image_url" | "file" | "input_audio" | "input_image" | "input_file"
                            if matches!(role, "user" | "tool") => {}
                        "refusal" if role == "assistant" => {
                            string(part.get("refusal"), &format!("{part_path}.refusal"), true)?;
                        }
                        _ => return Err(unsupported(&format!("{part_path}.type"))),
                    }
                }
            }
        }
        has_message |= refusal.is_some() || !calls.is_empty();
        for (call_index, call) in calls.iter().enumerate() {
            let call_path = format!("{path}.tool_calls[{call_index}]");
            string(call.get("id"), &format!("{call_path}.id"), false)?;
            let kind = string(call.get("type"), &format!("{call_path}.type"), false)?;
            if !matches!(kind, "function" | "custom") {
                return Err(unsupported(&format!("{call_path}.type")));
            }
            string(
                call.get(kind).and_then(|v| v.get("name")),
                &format!("{call_path}.{kind}.name"),
                false,
            )?;
            let data_field = if kind == "function" {
                "arguments"
            } else {
                "input"
            };
            string(
                call.get(kind).and_then(|v| v.get(data_field)),
                &format!("{call_path}.{kind}.{data_field}"),
                true,
            )?;
        }
    }
    if !has_message {
        return Err(ChatError::EmptyField {
            field: "messages".into(),
        });
    }
    for (field, value) in body.iter().filter(|(_, v)| !v.is_null()) {
        let valid = match field.as_str() {
            "n" => value.as_u64() == Some(1),
            "store" | "background" => value == false,
            "functions" => value.as_array().is_some_and(Vec::is_empty),
            "modalities" => value == &json!(["text"]),
            "audio" | "function_call" | "input" | "previous_response_id" | "conversation" => false,
            _ => true,
        };
        if !valid {
            return Err(unsupported(field));
        }
    }
    for field in ["stream", "parallel_tool_calls", "logprobs"] {
        if body
            .get(field)
            .is_some_and(|v| !v.is_null() && !v.is_boolean())
        {
            return Err(invalid(field));
        }
    }
    if let Some(options) = body.get("stream_options").filter(|v| !v.is_null()) {
        if !options.is_object() {
            return Err(invalid("stream_options"));
        }
        for field in ["include_usage", "include_obfuscation"] {
            if options
                .get(field)
                .is_some_and(|v| !v.is_null() && !v.is_boolean())
            {
                return Err(invalid(&format!("stream_options.{field}")));
            }
        }
        if body.get("stream") == Some(&Value::Bool(true))
            && options.get("include_obfuscation") == Some(&Value::Bool(true))
        {
            return Err(unsupported("stream_options.include_obfuscation"));
        }
    }
    Ok(())
}

// 用户输入和工具结果保留原值，空指令或 assistant 正文不生成上游内容块
pub(super) fn empty_history_content(role: &str, content: &Value) -> bool {
    can_omit_empty_text(role)
        && (content.is_null()
            || content == ""
            || content
                .as_array()
                .is_some_and(|parts| parts.iter().all(plain_empty_text)))
}

fn can_omit_empty_text(role: &str) -> bool {
    matches!(role, "system" | "developer" | "assistant")
}

fn plain_empty_text(part: &Value) -> bool {
    // 只移除纯文本占位，带缓存断点等附加字段的块交给目标转换器
    part.get("text")
        .is_some_and(|text| text.is_null() || text == "")
        && matches!(
            part.get("type").and_then(Value::as_str),
            Some("text" | "input_text" | "output_text")
        )
        && part.as_object().is_some_and(|fields| {
            fields
                .iter()
                .all(|(key, value)| matches!(key.as_str(), "type" | "text") || value.is_null())
        })
}

pub(super) fn empty_history_part(role: &str, part: &Value) -> bool {
    can_omit_empty_text(role) && plain_empty_text(part)
}

// 部分 Chat 客户端用显式 null 表示空文本，缺少 text 或其他类型仍按原字段报错
pub(super) fn block_text<'a>(
    value: Option<&'a Value>,
    part_path: &str,
) -> Result<&'a str, ChatError> {
    match value {
        Some(Value::Null) => Ok(""),
        value => string(value, &format!("{part_path}.text"), true),
    }
}

pub(super) fn response_format(body: &Map<String, Value>) -> Option<&Value> {
    body.get("response_format")
        .filter(|v| !v.is_null())
        .or_else(|| body.get("text")?.get("format").filter(|v| !v.is_null()))
}

pub(super) fn reasoning_effort(body: &Map<String, Value>) -> Option<&Value> {
    body.get("reasoning_effort")
        .filter(|v| !v.is_null())
        .or_else(|| {
            body.get("reasoning")?
                .get("effort")
                .filter(|v| !v.is_null())
        })
}

pub(super) fn stop_sequences(body: &Map<String, Value>) -> Result<Option<Value>, ChatError> {
    match body.get("stop") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(json!([text]))),
        Some(Value::Array(values)) => {
            for (index, value) in values.iter().enumerate() {
                if !value.is_string() {
                    return Err(invalid(&format!("stop[{index}]")));
                }
            }
            Ok((!values.is_empty()).then(|| Value::Array(values.clone())))
        }
        _ => Err(invalid("stop")),
    }
}

pub(super) fn function_parameters(function: &Value, path: &str) -> Result<Value, ChatError> {
    match function.get("parameters") {
        None | Some(Value::Null) => Ok(json!({"type":"object","properties":{}})),
        Some(schema) if schema.is_object() => Ok(schema.clone()),
        _ => Err(invalid(&format!("{path}.function.parameters"))),
    }
}

pub(super) fn string<'a>(
    value: Option<&'a Value>,
    path: &str,
    empty: bool,
) -> Result<&'a str, ChatError> {
    let value = value
        .filter(|v| !v.is_null())
        .ok_or_else(|| ChatError::MissingField {
            field: path.to_owned(),
        })?;
    let value = value.as_str().ok_or_else(|| ChatError::InvalidType {
        field: path.to_owned(),
        expected: "a string",
    })?;
    if !empty && value.trim().is_empty() {
        return Err(ChatError::EmptyField {
            field: path.to_owned(),
        });
    }
    Ok(value)
}

/// 识别工具返回的序列化图文块，只将自包含图片提升为媒体，其他结果仍是文本
pub(super) fn serialized_tool_images(content: &Value) -> Option<Value> {
    let text = content.as_str()?.trim_start();
    if !text.starts_with('[') {
        return None;
    }
    let parts: Vec<Value> = serde_json::from_str(text).ok()?;
    let mut has_image = false;
    for part in &parts {
        let fields = part.as_object()?;
        let (url, detail) = match part["type"].as_str()? {
            "text" | "input_text" if fields.len() == 2 && part["text"].is_string() => continue,
            "input_image"
                if fields
                    .keys()
                    .all(|k| matches!(k.as_str(), "type" | "image_url" | "detail")) =>
            {
                (part["image_url"].as_str()?, part.get("detail"))
            }
            "image_url" if fields.len() == 2 => {
                let image = part["image_url"].as_object()?;
                if !image.keys().all(|k| matches!(k.as_str(), "url" | "detail")) {
                    return None;
                }
                (image.get("url")?.as_str()?, image.get("detail"))
            }
            _ => return None,
        };
        let (mime, data) = url.strip_prefix("data:image/")?.split_once(";base64,")?;
        if mime.is_empty()
            || data.trim().is_empty()
            || detail
                .is_some_and(|v| !matches!(v.as_str(), Some("auto" | "low" | "high" | "original")))
        {
            return None;
        }
        has_image = true;
    }
    has_image.then_some(Value::Array(parts))
}

pub(crate) fn request_facts(body: &Map<String, Value>) -> RequestFacts {
    let search = body.get("web_search_options");
    RequestFacts {
        max_output_tokens: ["max_completion_tokens", "max_tokens", "max_output_tokens"]
            .into_iter()
            .find_map(|key| body.get(key).and_then(Value::as_u64)),
        tools: body
            .get("tools")
            .and_then(Value::as_array)
            .is_some_and(|v| !v.is_empty())
            || search.is_some_and(|v| !v.is_null()),
        requires_web_search: search.is_some_and(Value::is_object),
        // 只读取协议内容块，不将工具参数、扩展字段或 schema 示例解释为请求能力
        vision: body
            .get("messages")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .any(|message| {
                let content = &message["content"];
                content.as_array().is_some_and(|parts| {
                    parts.iter().any(|part| {
                        matches!(part["type"].as_str(), Some("image_url" | "input_image"))
                    })
                }) || (message["role"] == "tool" && serialized_tool_images(content).is_some())
            }),
        image_generation: body
            .get("tools")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .any(|tool| tool.get("type").and_then(Value::as_str) == Some("image_generation")),
        reasoning: body.get("reasoning_effort").is_some_and(|v| !v.is_null())
            || body.get("reasoning").is_some_and(Value::is_object),
        json_schema: response_format(body)
            .and_then(|v| v.get("type"))
            .and_then(Value::as_str)
            == Some("json_schema"),
        ..RequestFacts::default()
    }
}

pub(crate) fn request_effort(body: &Map<String, Value>) -> Option<&str> {
    reasoning_effort(body).and_then(Value::as_str)
}

/// 将无格式约束的 custom 工具表达为字符串参数，受约束格式必须由目标原生支持
pub fn custom_tool_schema(format: Option<&Value>, path: &str) -> Result<Value, ChatError> {
    if let Some(format) = format.filter(|value| !value.is_null()) {
        if !format.is_object() {
            return Err(invalid(path));
        }
        if string(format.get("type"), &format!("{path}.type"), false)? != "text" {
            return Err(unsupported(path));
        }
    }
    Ok(
        json!({"type":"object","properties":{"input":{"type":"string"}},"required":["input"],"additionalProperties":false}),
    )
}
