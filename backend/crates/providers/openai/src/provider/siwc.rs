//! SIWC 通过无状态 Responses HTTP 发送完整输入，避免隐式丢失续接上下文

use gateway_core::error::ProviderError;
use serde_json::{Map, Value, json};

pub(super) fn prepare(body: &mut Map<String, Value>) -> Result<(), ProviderError> {
    if ["previous_response_id", "conversation", "prompt"]
        .iter()
        .any(|key| body.get(*key).is_some_and(|v| !v.is_null()))
    {
        return Err(ProviderError::invalid_request(
            "Sign in with ChatGPT requires full input history over HTTP.",
        ));
    }
    if body.get("background") == Some(&Value::Bool(true)) {
        return Err(ProviderError::invalid_request(
            "Sign in with ChatGPT does not support background responses.",
        ));
    }
    if let Some(input) = body.get_mut("input") {
        if input.is_string() {
            *input = json!([{"role":"user","content":input.take()}]);
        }
        if let Some(items) = input.as_array_mut() {
            for item in items {
                if let Some(message) = item.as_object_mut()
                    && message.get("role").and_then(Value::as_str) == Some("system")
                {
                    message.insert("role".to_owned(), Value::String("developer".to_owned()));
                    if message.get("type").and_then(Value::as_str) == Some("message") {
                        message.shift_remove("type");
                    }
                }
            }
        }
    }
    // 只收敛已知不支持的生成参数，工具等语义由上游明确接受或拒绝
    for key in [
        "background",
        "conversation",
        "previous_response_id",
        "prompt",
        "client_metadata",
        "max_output_tokens",
        "max_tool_calls",
        "metadata",
        "moderation",
        "multi_agent",
        "prompt_cache_retention",
        "safety_identifier",
        "temperature",
        "top_logprobs",
        "top_p",
        "truncation",
        "user",
    ] {
        body.shift_remove(key);
    }
    body.insert("store".to_owned(), Value::Bool(false));
    Ok(())
}
