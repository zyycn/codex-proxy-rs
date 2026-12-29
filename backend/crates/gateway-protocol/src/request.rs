//! 跨协议请求头身份分类、正文能力要求与请求观测事实

use serde_json::{Map, Value};

pub use crate::capabilities::{Daybreak, RequestFacts};
pub use crate::string_digests::{JsonBodyBuffer, StringDigests};

use crate::anthropic::{self, ANTHROPIC_PROTOCOL, messages_request_effort};
use crate::chat_completions::{self, CHAT_PROTOCOL};
use crate::genai::{self, GENAI_PROTOCOL};
use crate::openai::{OPENAI_PROTOCOL, codex_responses_request_semantics_with_turn_metadata};

/// 按小写头名识别所有入口的客户端凭据和账号身份，与本次请求采用的协议无关
#[must_use]
pub fn is_client_credential_header(name: &str) -> bool {
    matches!(
        name,
        "authorization" | "cookie" | "cookie2" | anthropic::API_KEY_HEADER | genai::API_KEY_HEADER
    ) || crate::openai::is_private_request_header(name)
}

/// 安装标识保留在入站上下文，但不能随客户端业务头继承到所选账号
#[must_use]
pub fn is_client_identity_header(name: &str) -> bool {
    name == crate::openai::INSTALLATION_ID_HEADER || is_client_credential_header(name)
}

/// 与执行 Provider 无关的逻辑请求观测
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RequestObservation {
    /// 当前请求与已核实续接配置共同确定的推理强度
    pub reasoning_effort: Option<String>,
    /// 协议声明派生的推理预设
    pub reasoning_preset: Option<String>,
    /// 协议声明的请求类型，可信内部分类由调用方覆盖
    pub request_kind: Option<String>,
    /// 协议声明的子代理类型
    pub subagent_kind: Option<String>,
    /// 当前请求是否声明压缩
    pub compact: bool,
}

/// 计数入口的生成封套优先于顶层内容，沿用生成请求的协议观测
#[must_use]
pub fn token_count_observation(
    protocol: &str,
    body: &Map<String, Value>,
    context: &Map<String, Value>,
) -> RequestObservation {
    let body = if protocol == GENAI_PROTOCOL {
        genai::count_tokens_request(body).unwrap_or(body)
    } else {
        body
    };
    request_observation(protocol, body, context, None)
}

/// 旧配置只由状态所属 Provider 提供，是否继承仍由当前协议的续接语义决定
#[must_use]
pub fn request_observation(
    protocol: &str,
    body: &Map<String, Value>,
    context: &Map<String, Value>,
    previous_reasoning_effort_override: Option<&str>,
) -> RequestObservation {
    match protocol {
        OPENAI_PROTOCOL => {
            let semantics = codex_responses_request_semantics_with_turn_metadata(
                body,
                crate::openai::context_turn_metadata(body, context),
                previous_reasoning_effort_override,
            );
            RequestObservation {
                reasoning_effort: semantics.reasoning_effort,
                reasoning_preset: semantics.reasoning_preset.map(str::to_owned),
                request_kind: semantics.request_kind,
                subagent_kind: semantics.subagent_kind,
                compact: semantics.compact,
            }
        }
        CHAT_PROTOCOL => RequestObservation {
            reasoning_effort: chat_completions::request_effort(body).map(str::to_owned),
            ..RequestObservation::default()
        },
        ANTHROPIC_PROTOCOL => RequestObservation {
            reasoning_effort: messages_request_effort(body).map(str::to_owned),
            ..RequestObservation::default()
        },
        GENAI_PROTOCOL => RequestObservation {
            reasoning_effort: genai::thinking_level(body).map(str::to_ascii_lowercase),
            ..RequestObservation::default()
        },
        _ => RequestObservation::default(),
    }
}

/// 只读取原始字符串，留给调用方决定空白、长度和隔离规则
#[must_use]
pub fn prompt_cache_key(body: &Map<String, Value>) -> Option<&str> {
    body.get("prompt_cache_key").and_then(Value::as_str)
}

/// 按协议提取能力事实，未知协议保留空事实供其 owner 补齐
#[must_use]
pub fn request_facts(protocol: &str, body: &Map<String, Value>) -> RequestFacts {
    let mut facts = RequestFacts::default();
    match protocol {
        OPENAI_PROTOCOL => {
            facts.requires_web_search = crate::openai::web_search::is_required(body);
            facts.daybreak = body
                .get("access_programs")
                .and_then(|programs| programs.get("cyber"))
                .and_then(Value::as_str)
                .and_then(Daybreak::parse);
            facts.max_output_tokens = body
                .get("max_output_tokens")
                .and_then(Value::as_u64)
                .filter(|n| *n > 0);
            facts.image_generation = declares_image_generation(body);
            if let Some(items) = body.get("input").and_then(Value::as_array) {
                for item in items {
                    let kind = item.get("type").and_then(Value::as_str);
                    facts.vision = facts.vision || responses_item_has_image(item, kind);
                    if !facts.image_generation
                        && kind == Some("additional_tools")
                        && contains_image_tool(item.get("tools"))
                    {
                        facts.image_generation = true;
                    }
                    if facts.vision && facts.image_generation {
                        break;
                    }
                }
            }
            facts.reasoning = body.get("reasoning").is_some_and(Value::is_object);
            facts.json_schema = body
                .get("text")
                .and_then(|v| v.get("format"))
                .and_then(|v| v.get("type"))
                .and_then(Value::as_str)
                == Some("json_schema");
            facts.native_continuation = body
                .get("previous_response_id")
                .and_then(Value::as_str)
                .is_some();
        }
        ANTHROPIC_PROTOCOL => {
            facts.max_output_tokens = body.get("max_tokens").and_then(Value::as_u64);
            facts.vision = body
                .get("messages")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|message| message.get("content")?.as_array())
                .flatten()
                .any(messages_block_has_image);
            facts.reasoning = body
                .get("thinking")
                .and_then(|v| v.get("type"))
                .and_then(Value::as_str)
                .is_some_and(|v| matches!(v, "enabled" | "adaptive"));
            facts.json_schema = body
                .get("output_config")
                .and_then(|v| v.get("format"))
                .and_then(|v| v.get("type"))
                .and_then(Value::as_str)
                == Some("json_schema");
        }
        GENAI_PROTOCOL => genai::request_facts(body, &mut facts),
        CHAT_PROTOCOL => return chat_completions::request_facts(body),
        _ => return facts,
    }
    facts.tools = body
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|tools| !tools.is_empty());
    facts
}

/// 原生工具声明授权上游生成图片，Codex 的被动 namespace 与图片输入不属于该权限
fn declares_image_generation(body: &Map<String, Value>) -> bool {
    contains_image_tool(body.get("tools"))
        || body.get("tool_choice").is_some_and(|choice| {
            is_image_tool(choice)
                || (choice.get("type").and_then(Value::as_str) == Some("allowed_tools")
                    && contains_image_tool(choice.get("tools")))
        })
}

fn contains_image_tool(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_array)
        .is_some_and(|tools| tools.iter().any(is_image_tool))
}

fn is_image_tool(value: &Value) -> bool {
    value.get("type").and_then(Value::as_str) == Some("image_generation")
}

fn responses_item_has_image(item: &Value, kind: Option<&str>) -> bool {
    let content = match kind {
        Some("message") => item.get("content"),
        None if item.get("role").is_some_and(Value::is_string) => item.get("content"),
        Some("function_call_output" | "custom_tool_call_output") => item.get("output"),
        Some("computer_call_output") => return item["output"]["type"] == "computer_screenshot",
        _ => return false,
    };
    content
        .and_then(Value::as_array)
        .is_some_and(|parts| parts.iter().any(|part| part["type"] == "input_image"))
}

fn messages_block_has_image(block: &Value) -> bool {
    match block["type"].as_str() {
        Some("tool_result") => block["content"]
            .as_array()
            .is_some_and(|parts| parts.iter().any(messages_media_has_image)),
        Some("web_fetch_tool_result") => {
            let result = &block["content"];
            result["type"] == "web_fetch_result" && document_has_image(&result["content"])
        }
        _ => messages_media_has_image(block),
    }
}

fn messages_media_has_image(block: &Value) -> bool {
    block["type"] == "image" || document_has_image(block)
}

fn document_has_image(block: &Value) -> bool {
    block["type"] == "document"
        && block["source"]["type"] == "content"
        && block["source"]["content"]
            .as_array()
            .is_some_and(|parts| parts.iter().any(|part| part["type"] == "image"))
}

/// 顶层 JSON 对象流式语法检查失败分类
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonObjectSyntaxError {
    MalformedJson,
    ExpectedObject,
}

/// 零 DOM 分配校验输入是否为合法顶层 JSON 对象，避免在多阶段链路中重复构建 `Value` 树
pub fn validate_top_level_json_object(body: &[u8]) -> Result<(), JsonObjectSyntaxError> {
    struct TopLevelJsonObject;

    impl<'de> serde::Deserialize<'de> for TopLevelJsonObject {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct ObjectVisitor;

            impl<'de> serde::de::Visitor<'de> for ObjectVisitor {
                type Value = TopLevelJsonObject;

                fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    formatter.write_str("a JSON object")
                }

                fn visit_map<A: serde::de::MapAccess<'de>>(
                    self,
                    mut map: A,
                ) -> Result<Self::Value, A::Error> {
                    while map
                        .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                        .is_some()
                    {}
                    Ok(TopLevelJsonObject)
                }
            }

            deserializer.deserialize_map(ObjectVisitor)
        }
    }

    serde_json::from_slice::<TopLevelJsonObject>(body)
        .map(|_| ())
        .map_err(|error| {
            if error.is_data() {
                JsonObjectSyntaxError::ExpectedObject
            } else {
                JsonObjectSyntaxError::MalformedJson
            }
        })
}
