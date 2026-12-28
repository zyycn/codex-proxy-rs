//! Codex 历史项回传形状的只读摘要投影，不改写或留存业务正文

use std::hash::{Hash, Hasher};

use gateway_protocol::request::StringDigests;
use serde_json::Value;
use sha2::{Digest, Sha256};

// 基准：openai/codex rust-v0.174.0，models.rs 的 ResponseItem 及嵌套线协议
// https://github.com/openai/codex/blob/2d42293d1d32079068f1e4ed8aa70fdbf146ec01/codex-rs/protocol/src/models.rs
// 官方先解析类型再回传，不能直接比较上游 JSON 中未被客户端保留的字段
#[derive(Clone, Copy)]
enum Shape {
    Item,
    Content,
    AgentContent,
    ToolOutput,
    Summary,
    ReasoningContent,
    WebSearchAction,
    ShellAction,
    ConfigurationReasoning,
}

pub(super) enum HistoryItem<'a> {
    Input(&'a Value),
    Output(&'a Value),
    OutputWithoutReasoningId(&'a Value),
}

impl Hash for HistoryItem<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        let (value, omit_id) = match self {
            Self::Input(value) | Self::Output(value) => (value, false),
            Self::OutputWithoutReasoningId(value) => (value, true),
        };
        hash_projected(value, Shape::Item, omit_id, state);
        let kind = value["type"].as_str().unwrap_or_default();
        if fields(Shape::Item, kind, value).is_some()
            && !matches!(
                kind,
                "additional_tools" | "configuration_update" | "compaction_trigger"
            )
        {
            // 上游 JSON 的结果元数据被官方 skip_deserializing，客户端回传的宿主结果则必须比较
            if matches!(self, Self::Input(_)) {
                hash_tool_results(value, state);
            } else {
                false.hash(state);
            }
        }
    }
}

fn hash_value<H: Hasher>(value: &Value, shape: Shape, state: &mut H) {
    hash_projected(value, shape, false, state);
}

fn hash_projected<H: Hasher>(value: &Value, shape: Shape, omit_id: bool, state: &mut H) {
    if let Some(items) = value.as_array()
        && !matches!(shape, Shape::Item)
    {
        0_u8.hash(state);
        items.len().hash(state);
        for item in items {
            hash_value(item, shape, state);
        }
        return;
    }
    let kind = value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let kind = match (shape, kind) {
        (Shape::Item, "compaction_summary") => "compaction",
        (Shape::ConfigurationReasoning, _) => "",
        _ => kind,
    };
    let Some(fields) = value.as_object().and_then(|_| fields(shape, kind, value)) else {
        // 未知类型和非对象值仍按原值比较，不能像客户端 Other 一样合并不同正文
        1_u8.hash(state);
        value.hash(state);
        return;
    };
    2_u8.hash(state);
    kind.hash(state);
    for field in fields {
        let child = &value[*field];
        match (shape, kind, *field) {
            // 只投影这一项的顶层 ID，不复制密文，也不改写出站正文
            (Shape::Item, "reasoning", "id") if omit_id => Value::Null.hash(state),
            // 空 reasoning.content 在官方序列化时省略，其他空数组仍是有意义的值
            (Shape::Item, "reasoning", "content") if child.is_null() => {
                hash_value(&Value::Array(Vec::new()), Shape::ReasoningContent, state);
            }
            (Shape::Item, "message", "content") => hash_value(child, Shape::Content, state),
            (Shape::Item, "agent_message", "content") => {
                hash_value(child, Shape::AgentContent, state);
            }
            (Shape::Item, "reasoning", "summary") => hash_value(child, Shape::Summary, state),
            (Shape::Item, "reasoning", "content") => {
                hash_value(child, Shape::ReasoningContent, state);
            }
            (Shape::Item, "function_call_output" | "custom_tool_call_output", "output") => {
                hash_value(child, Shape::ToolOutput, state);
            }
            (Shape::Item, "web_search_call", "action") => {
                hash_value(child, Shape::WebSearchAction, state);
            }
            (Shape::Item, "local_shell_call", "action") => {
                hash_value(child, Shape::ShellAction, state);
            }
            (Shape::Item, "configuration_update", "reasoning") => {
                hash_value(child, Shape::ConfigurationReasoning, state);
            }
            // arguments、工具定义、schema、annotations 和 logprobs 都保留完整 JSON
            _ => child.hash(state),
        }
    }
}

fn fields(shape: Shape, kind: &str, value: &Value) -> Option<&'static [&'static str]> {
    Some(match (shape, kind) {
        (Shape::Item, "additional_tools") => &["id", "role", "tools"],
        (Shape::Item, "message") => &[
            "encrypted_content",
            "status",
            "id",
            "role",
            "content",
            "phase",
        ],
        (Shape::Item, "agent_message") => &["id", "author", "recipient", "content"],
        (Shape::Item, "reasoning") => &["id", "summary", "content", "encrypted_content"],
        (Shape::Item, "local_shell_call") => {
            &["encrypted_content", "id", "call_id", "status", "action"]
        }
        (Shape::Item, "function_call") => &[
            "encrypted_content",
            "status",
            "id",
            "name",
            "namespace",
            "arguments",
            "encrypted_function_args",
            "call_id",
        ],
        (Shape::Item, "tool_search_call") => &[
            "encrypted_content",
            "id",
            "call_id",
            "status",
            "execution",
            "arguments",
        ],
        (Shape::Item, "function_call_output") => &["id", "call_id", "name", "namespace", "output"],
        (Shape::Item, "custom_tool_call") => &[
            "encrypted_content",
            "id",
            "status",
            "call_id",
            "name",
            "namespace",
            "input",
        ],
        (Shape::Item, "custom_tool_call_output") => &["id", "call_id", "name", "output"],
        (Shape::Item, "tool_search_output") => &["id", "call_id", "status", "execution", "tools"],
        (Shape::Item, "web_search_call") => &["encrypted_content", "id", "status", "action"],
        (Shape::Item, "image_generation_call") => &[
            "encrypted_content",
            "id",
            "status",
            "revised_prompt",
            "result",
        ],
        (Shape::Item, "compaction" | "compaction_summary" | "context_compaction") => {
            &["id", "encrypted_content"]
        }
        (Shape::Item, "configuration_update") => &["reasoning"],
        (Shape::Item, "compaction_trigger") => &[],
        (Shape::Content | Shape::AgentContent | Shape::ToolOutput, "input_text")
        | (Shape::Summary, "summary_text")
        | (Shape::ReasoningContent, "reasoning_text" | "text") => &["text"],
        (Shape::Content, "output_text") => &["text", "annotations", "logprobs"],
        (Shape::AgentContent | Shape::ToolOutput, "encrypted_content") => &["encrypted_content"],
        (Shape::Content | Shape::ToolOutput, "input_image") => {
            if value.get("image_url").is_some_and(Value::is_string) {
                &["image_url", "detail"]
            } else {
                &["file_id", "detail"]
            }
        }
        (Shape::Content | Shape::ToolOutput, "input_audio") => {
            if value.get("audio_url").is_some_and(Value::is_string) {
                &["audio_url", "format", "prompt_cache_breakpoint"]
            } else {
                &["file_id", "format", "prompt_cache_breakpoint"]
            }
        }
        (Shape::WebSearchAction, "search") => &["query", "queries"],
        (Shape::WebSearchAction, "open_page") => &["url"],
        (Shape::WebSearchAction, "find_in_page") => &["url", "pattern"],
        (Shape::ShellAction, "exec") => {
            &["command", "timeout_ms", "working_directory", "env", "user"]
        }
        (Shape::ConfigurationReasoning, "") => &["effort"],
        _ => return None,
    })
}

fn hash_tool_results<H: Hasher>(item: &Value, state: &mut H) {
    // 官方比较宿主已记录的结果及调用绑定；反序列化会丢掉这些可信字段，不能借此忽略更新
    // result ID 只存在于客户端内存，线上可比较的事实是原始 metadata、调用位置、名称和参数
    for (index, call) in item["internal_chat_message_metadata_passthrough"]["executed_tool_calls"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        if let Some(result) = call.get("tool_result_metadata") {
            true.hash(state);
            (index, call.get("name"), call.get("arguments"), result).hash(state);
        }
    }
    false.hash(state);
}

// Value 的 Hash 忽略对象键顺序、保留数组顺序；摘要只在当前进程的连接租约内比较
pub(super) fn fingerprint(value: impl Hash, strings: Option<&StringDigests>) -> [u8; 32] {
    struct DigestHasher<'a>(Sha256, Option<&'a StringDigests>);

    impl Hasher for DigestHasher<'_> {
        fn write(&mut self, bytes: &[u8]) {
            // 每段都写入原长度，长段统一使用摘要，与是否分块接收或发生过改写无关
            self.0.update(bytes.len().to_le_bytes());
            if StringDigests::is_large(bytes) {
                let digest = self
                    .1
                    .and_then(|index| index.lookup(bytes))
                    .unwrap_or_else(|| Sha256::digest(bytes).into());
                self.0.update(digest);
            } else {
                self.0.update(bytes);
            }
        }

        fn finish(&self) -> u64 {
            u64::from_be_bytes(self.0.clone().finalize().as_chunks::<8>().0[0])
        }
    }

    let mut hasher = DigestHasher(Sha256::new(), strings);
    value.hash(&mut hasher);
    hasher.0.finalize().into()
}

// Chat 回填时重建消息 ID，函数调用只保留 call_id、名称和原始参数
// 只接受能逐项核对的完整输出，不跳过 reasoning 或拼接多条消息
#[derive(Hash)]
pub(super) enum ChatItem<'a> {
    Text(&'a str),
    Function {
        call_id: &'a str,
        name: &'a str,
        arguments: &'a str,
    },
    Input(&'a Value),
}

impl<'a> ChatItem<'a> {
    pub(super) fn replay(item: &'a Value) -> Option<Self> {
        if !item["encrypted_content"].is_null()
            || !(item["status"].is_null() || item["status"] == "completed")
        {
            return None;
        }
        match item["type"].as_str()? {
            "message" if item["role"] == "assistant" => {
                let [part] = item["content"].as_array()?.as_slice() else {
                    return None;
                };
                if part["type"] != "output_text"
                    || !(item["phase"].is_null() || item["phase"] == "final_answer")
                    || ["annotations", "logprobs"].iter().any(|key| {
                        !part[*key].is_null() && !part[*key].as_array().is_some_and(Vec::is_empty)
                    })
                {
                    return None;
                }
                Some(Self::Text(
                    part["text"].as_str().filter(|text| !text.is_empty())?,
                ))
            }
            "function_call"
                if item["namespace"].is_null() && item["encrypted_function_args"].is_null() =>
            {
                Some(Self::Function {
                    call_id: item["call_id"].as_str().filter(|id| !id.is_empty())?,
                    name: item["name"].as_str().filter(|name| !name.is_empty())?,
                    arguments: item["arguments"].as_str()?,
                })
            }
            _ => None,
        }
    }
}
