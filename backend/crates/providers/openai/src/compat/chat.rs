//! Chat 转换的目标档位、工具标识与 fast 协议头适配

use std::collections::{HashMap, HashSet};

use bytes::Bytes;
use gateway_core::engine::middleware::MiddlewareHeader;
use reqwest::header::HeaderMap;
use serde_json::{Map, Value};
use sha2::{Digest as _, Sha256};

/// 名称映射只属于本次 Chat 响应，历史调用 ID 在出站副本中保持成对关联
pub(crate) fn normalize_translated_codex_tools(
    body: &mut Map<String, Value>,
) -> HashMap<String, String> {
    let mut fields = Vec::new();
    for (field, value) in body.iter_mut() {
        match field.as_str() {
            "tools" | "input" => {
                if let Some(items) = value.as_array_mut() {
                    for item in items {
                        collect_tool_names(item, &mut fields);
                    }
                }
            }
            "tool_choice" => collect_tool_names(value, &mut fields),
            _ => {}
        }
    }
    // 先预留所有原名，避免别名抢占后面声明的合法名称
    let mut used = fields
        .iter()
        .filter_map(|value| value.as_str())
        .map(str::to_owned)
        .collect();
    let mut names = HashMap::new();
    for field in fields {
        let Some(name) = field.as_str() else { continue };
        if name.is_empty()
            || name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
            continue;
        }
        let alias = names.entry(name.to_owned()).or_insert_with(|| {
            let base: String = name
                .chars()
                .map(|ch| {
                    if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-') {
                        ch
                    } else {
                        '_'
                    }
                })
                .collect();
            unique_tool_alias(&base, &mut used)
        });
        *field = Value::String(alias.clone());
    }
    if let Some(input) = body.get_mut("input").and_then(Value::as_array_mut) {
        let mut used = input
            .iter()
            .filter_map(|item| item.get("call_id").and_then(Value::as_str))
            .map(str::to_owned)
            .collect();
        let mut ids = HashMap::new();
        for item in input.iter().filter(|item| {
            matches!(
                item.get("type").and_then(Value::as_str),
                Some("function_call" | "custom_tool_call")
            )
        }) {
            let Some(id) = item
                .get("call_id")
                .and_then(Value::as_str)
                .filter(|id| id.chars().count() > 64)
            else {
                continue;
            };
            ids.entry(id.to_owned()).or_insert_with(|| {
                let digest = hex::encode(Sha256::digest(id.as_bytes()));
                unique_tool_alias(&format!("call_{digest}"), &mut used)
            });
        }
        for item in input {
            if matches!(
                item.get("type").and_then(Value::as_str),
                Some(
                    "function_call"
                        | "custom_tool_call"
                        | "function_call_output"
                        | "custom_tool_call_output"
                )
            ) && let Some(alias) = item
                .get("call_id")
                .and_then(Value::as_str)
                .and_then(|id| ids.get(id))
            {
                item["call_id"] = alias.clone().into();
            }
        }
    }
    names
        .into_iter()
        .map(|(name, alias)| (alias, name))
        .collect()
}

fn collect_tool_names<'a>(tool: &'a mut Value, names: &mut Vec<&'a mut Value>) {
    match tool.get("type").and_then(Value::as_str) {
        Some(
            "function"
            | "custom"
            | "function_call"
            | "custom_tool_call"
            | "function_call_output"
            | "custom_tool_call_output",
        ) => {
            if let Some(name) = tool.get_mut("name") {
                names.push(name);
            }
        }
        Some("namespace" | "allowed_tools" | "additional_tools" | "tool_search_output") => {
            if let Some(tools) = tool.get_mut("tools").and_then(Value::as_array_mut) {
                for tool in tools {
                    collect_tool_names(tool, names);
                }
            }
        }
        _ => {}
    }
}

fn unique_tool_alias(base: &str, used: &mut HashSet<String>) -> String {
    // 调用方只传入 ASCII 名称或十六进制摘要，可按字节截取 Codex 标识上限
    let mut candidate = base[..base.len().min(64)].to_owned();
    let mut index = 0;
    while !used.insert(candidate.clone()) {
        index += 1;
        let suffix = format!("_{index}");
        candidate = format!("{}{suffix}", &base[..base.len().min(64 - suffix.len())]);
    }
    candidate
}

pub(crate) fn normalize_translated_codex_service_tier(body: &mut Map<String, Value>) {
    // 转换生成的默认档位沿用 Codex 客户端的省略表达，原生 Responses 保留调用方声明
    if matches!(
        body.get("service_tier").and_then(Value::as_str),
        Some("auto" | "default")
    ) {
        body.shift_remove("service_tier");
    }
}

pub(crate) fn add_translated_fast_beta(headers: &mut Vec<MiddlewareHeader>, forwarded: &HeaderMap) {
    const BETA: &[u8] = b"fast-mode-2026-02-01";
    let values = if headers
        .iter()
        .any(|header| header.name().eq_ignore_ascii_case("anthropic-beta"))
    {
        headers
            .iter()
            .filter(|header| header.name().eq_ignore_ascii_case("anthropic-beta"))
            .map(|header| header.value().as_ref())
            .collect::<Vec<_>>()
    } else {
        forwarded
            .get_all("anthropic-beta")
            .iter()
            .map(|value| value.as_bytes())
            .collect()
    };
    let mut joined = Vec::new();
    for value in values {
        if !joined.is_empty() {
            joined.push(b',');
        }
        joined.extend_from_slice(value);
    }
    if !joined
        .split(|byte| *byte == b',')
        .any(|token| token.trim_ascii() == BETA)
    {
        if !joined.is_empty() {
            joined.push(b',');
        }
        joined.extend_from_slice(BETA);
    }
    // 出站中间件头优先于透传头，合并后一次写入，保留调用方已有 beta
    headers.retain(|header| !header.name().eq_ignore_ascii_case("anthropic-beta"));
    headers.push(MiddlewareHeader::new("anthropic-beta", Bytes::from(joined)));
}
