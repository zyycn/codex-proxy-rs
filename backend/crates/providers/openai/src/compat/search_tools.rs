//! 识别托管搜索声明并适配 Codex 的搜索工具名称

use serde_json::{Map, Value};

pub(super) fn normalize_search_tool_aliases(body: &mut Map<String, Value>) {
    for (field, value) in body {
        match field.as_str() {
            "tools" | "input" => {
                if let Some(items) = value.as_array_mut() {
                    for item in items {
                        normalize_search_tool(item);
                    }
                }
            }
            "tool_choice" => normalize_search_tool(value),
            _ => {}
        }
    }
}

fn normalize_search_tool(tool: &mut Value) {
    match tool.get("type").and_then(Value::as_str) {
        Some("web_search_preview" | "web_search_preview_2025_03_11") => {
            tool["type"] = "web_search".into();
        }
        Some("allowed_tools" | "additional_tools" | "tool_search_output" | "namespace") => {
            if let Some(tools) = tool.get_mut("tools").and_then(Value::as_array_mut) {
                for tool in tools {
                    normalize_search_tool(tool);
                }
            }
        }
        _ => {}
    }
}

pub(crate) fn declares_hosted_search(body: &Map<String, Value>) -> bool {
    body.get("tools")
        .and_then(Value::as_array)
        .is_some_and(|tools| tools_declare_search(tools))
        || body
            .get("input")
            .and_then(Value::as_array)
            .is_some_and(|input| {
                input.iter().any(|item| {
                    matches!(
                        item.get("type").and_then(Value::as_str),
                        Some("additional_tools" | "tool_search_output")
                    ) && item
                        .get("tools")
                        .and_then(Value::as_array)
                        .is_some_and(|tools| tools_declare_search(tools))
                })
            })
}

pub(super) fn tools_declare_search(tools: &[Value]) -> bool {
    tools.iter().any(|tool| {
        tool.get("type")
            .and_then(Value::as_str)
            .is_some_and(|kind| kind == "web_search" || kind.starts_with("web_search_preview"))
    })
}
