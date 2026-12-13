//! SIWC 的 Responses HTTP 与 WebSocket 共用无持久化的请求格式

use gateway_core::error::ProviderError;
use serde_json::{Map, Value};

/// 账号隔离会清除无归属的 conversation，须在此之前拒绝无法解析的引用
pub(crate) fn validate(body: &Map<String, Value>) -> Result<(), ProviderError> {
    if ["conversation", "prompt"]
        .iter()
        .any(|key| body.get(*key).is_some_and(|v| !v.is_null()))
    {
        return Err(ProviderError::invalid_request(
            "Sign in with ChatGPT does not support conversation or prompt references.",
        ));
    }
    if body.get("background") == Some(&Value::Bool(true)) {
        return Err(ProviderError::invalid_request(
            "Sign in with ChatGPT does not support background responses.",
        ));
    }
    Ok(())
}

pub(crate) fn prepare(body: &mut Map<String, Value>, reasoning_effort_override: Option<&Value>) {
    // 订阅共享拒绝 configuration_update，只接受请求级推理强度
    if let Some(Value::Array(input)) = body.get_mut("input") {
        input.retain(|item| {
            item.get("type").and_then(Value::as_str) != Some("configuration_update")
        });
    }
    if let Some(effort) = reasoning_effort_override {
        let reasoning = body.entry("reasoning").or_insert(Value::Null);
        if reasoning.is_null() || reasoning.is_object() {
            reasoning["effort"] = effort.clone();
        }
    }

    // 只收敛已知不支持的生成参数，工具等语义由上游明确接受或拒绝
    for key in [
        "background",
        "conversation",
        "prompt",
        "client_metadata",
        "max_tool_calls",
        "metadata",
        "moderation",
        "multi_agent",
        "safety_identifier",
        "top_logprobs",
        "top_p",
        "truncation",
        "user",
    ] {
        body.shift_remove(key);
    }
    if body.get("previous_response_id").is_some_and(Value::is_null) {
        body.shift_remove("previous_response_id");
    }
    body.insert("store".to_owned(), Value::Bool(false));
}

/// SIWC 达到输出上限后可以在原连接显式续接，其他不完整终态不能据此恢复
pub(super) fn output_limit_id(value: &Value) -> Option<&str> {
    if value.get("type")?.as_str()? != "response.incomplete"
        || value
            .pointer("/response/incomplete_details/reason")?
            .as_str()?
            != "max_output_tokens"
    {
        return None;
    }
    value
        .pointer("/response/id")?
        .as_str()
        .filter(|id| !id.is_empty())
}
