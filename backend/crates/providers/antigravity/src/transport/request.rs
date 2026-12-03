//! 合成系统提示、处理思考签名并改写身份字段，其他字段保留原始 JSON 字节

use serde::Deserialize;
use serde_json::value::RawValue;

use super::{
    json::{Edit, Fields, edit_object},
    unsent,
};
use gateway_core::error::{ProviderError, ProviderErrorKind};

pub(super) fn request_body(
    body: &[u8],
    instruction: Option<&RawValue>,
    count: bool,
    model: Option<&str>,
) -> Result<Box<RawValue>, ProviderError> {
    let rewrite = || {
        let raw: &RawValue = serde_json::from_slice(body)?;
        let instruction = instruction
            .map(|prompt| prepend_system_prompt(raw, prompt))
            .transpose()?;
        edit_object(
            raw,
            |name, value| {
                // Gateway 入口的本地状态不能声明成 OAuth 生成请求字段；正文和工具参数不递归改写
                if matches!(name, "hasFingerprintSet" | "has_fingerprint_set") {
                    return Ok(Edit::Remove);
                }
                // 合并到已有的字段处理，避免为签名再解析、复制和校验整个请求
                if name == "contents" {
                    return super::signatures::prepare_contents(value, model);
                }
                if (instruction.is_some()
                    && matches!(name, "systemInstruction" | "system_instruction"))
                    || (count
                        && matches!(
                            name,
                            "model"
                                | "safetySettings"
                                | "safety_settings"
                                | "toolConfig"
                                | "tool_config"
                                | "labels"
                                | "sessionId"
                                | "session_id"
                        ))
                {
                    return Ok(Edit::Remove);
                }
                if name == "labels" && value.get().starts_with('{') {
                    // CLI Gateway 添加的产品归属标识不属于个人 OAuth 身份；会话和业务标签保留
                    return edit_object(
                        value,
                        |label, _| {
                            Ok(
                                if matches!(
                                    label,
                                    "client"
                                        | "goog-originating-logical-product-id"
                                        | "goog-originating-service-id"
                                ) {
                                    Edit::Remove
                                } else {
                                    Edit::Keep
                                },
                            )
                        },
                        None,
                    )
                    .map(Edit::Replace);
                }
                Ok(Edit::Keep)
            },
            instruction
                .as_deref()
                .map(|value| ("systemInstruction", value)),
        )
    };
    rewrite().map_err(|error| unsent(ProviderErrorKind::InvalidRequest).with_source(error))
}

fn prepend_system_prompt(
    request: &RawValue,
    prompt: &RawValue,
) -> Result<Box<RawValue>, serde_json::Error> {
    let Fields(fields) = serde_json::from_str(request.get())?;
    let client = ["systemInstruction", "system_instruction"]
        .into_iter()
        .find_map(|key| {
            fields
                .iter()
                .rev()
                .find(|(name, _)| name == key)
                .map(|(_, value)| *value)
        });
    let Some(client) = client.filter(|value| value.get() != "null") else {
        return Ok(prompt.to_owned());
    };
    #[derive(Deserialize)]
    struct Content<'a> {
        #[serde(default, borrow)]
        parts: Vec<&'a RawValue>,
    }
    let mut parts = serde_json::from_str::<Content<'_>>(prompt.get())?.parts;
    // 客户端系统指令还包含规则、工具说明和工作区上下文，不能按身份提示整体替换
    parts.extend(serde_json::from_str::<Content<'_>>(client.get())?.parts);
    let parts = serde_json::value::to_raw_value(&parts)?;
    edit_object(
        client,
        |name, _| {
            Ok(if name == "parts" {
                Edit::Remove
            } else {
                Edit::Keep
            })
        },
        Some(("parts", &parts)),
    )
}
