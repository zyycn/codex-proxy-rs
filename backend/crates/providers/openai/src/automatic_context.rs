//! 自动上下文定位与 Desktop Git XML/JSON 编解码，供画像与隐私规则共用

use gateway_core::settings::privacy::{PrivacyScope, PrivacyTextTarget};
use serde_json::Value;

pub(crate) const CONTEXT_FIELD: &str = "input";

struct MessageContext {
    scope: PrivacyScope,
    kind: &'static str,
    open: &'static str,
    close: &'static str,
}

const USER_CONTEXTS: &[MessageContext] = &[
    MessageContext {
        scope: PrivacyScope::DesktopGitContext,
        kind: "additional_content.codex_git_state",
        open: "<external_codex_git_state>",
        close: "</external_codex_git_state>",
    },
    MessageContext {
        scope: PrivacyScope::EnvironmentText,
        kind: "environments.environment_context",
        open: "<environment_context>",
        close: "</environment_context>",
    },
];
const DEVELOPER_CONTEXTS: &[MessageContext] = &[MessageContext {
    scope: PrivacyScope::EnvironmentText,
    kind: "additional_content.codex_apps_client_time_context",
    open: "<codex_apps_client_time_context>",
    close: "</codex_apps_client_time_context>",
}];

pub(crate) fn is_complete(target: &PrivacyTextTarget, text: &str) -> bool {
    let trimmed = text.trim();
    trimmed.starts_with(target.open) && trimmed.ends_with(target.close)
}

/// 同一轮投影共用位置，改写或删除输入后由调用方丢弃索引
pub(crate) fn locate_contexts(
    body: &Value,
    mut visit: impl FnMut() -> Result<(), &'static str>,
) -> Result<Vec<PrivacyTextTarget>, &'static str> {
    let mut targets = Vec::new();
    let Some(items) = body.get(CONTEXT_FIELD).and_then(Value::as_array) else {
        return Ok(targets);
    };
    for (item_index, item) in items.iter().enumerate() {
        visit()?;
        // Codex 将不受信任的附加上下文作为独立输出发送，有 call_id 的真实工具结果不参与改写
        if item["type"] == "function_call_output"
            && item["namespace"] == "agent"
            && item["name"] == "codex_git_state"
            && item.get("call_id").is_none()
            && item["output"].is_string()
        {
            targets.push(PrivacyTextTarget {
                scope: PrivacyScope::DesktopGitContext,
                path: format!("/{CONTEXT_FIELD}/{item_index}/output"),
                open: "<environment_context>",
                close: "</environment_context>",
                identified: true,
            });
            continue;
        }
        let candidates = match item.get("role").and_then(Value::as_str) {
            Some("user") => USER_CONTEXTS,
            Some("developer") => DEVELOPER_CONTEXTS,
            _ => continue,
        };
        let Some(parts) = item.get("content").and_then(Value::as_array) else {
            continue;
        };
        let kinds = item
            .get("internal_chat_message_metadata_passthrough")
            .and_then(|metadata| metadata.get("content_item_kinds"));
        for (index, part) in parts.iter().enumerate() {
            visit()?;
            if part.get("type").and_then(Value::as_str) != Some("input_text") {
                continue;
            }
            let Some(text) = part.get("text").and_then(Value::as_str) else {
                continue;
            };
            // 存在类型标记时以它为准，不能把用户引用的 XML 当作自动上下文
            let candidate = if let Some(kinds) = kinds {
                let kind = kinds.get(index).and_then(Value::as_str);
                candidates.iter().find(|c| Some(c.kind) == kind)
            } else {
                let trimmed = text.trim();
                candidates
                    .iter()
                    .find(|c| trimmed.starts_with(c.open) && trimmed.ends_with(c.close))
            };
            let Some(candidate) = candidate else { continue };
            targets.push(PrivacyTextTarget {
                scope: candidate.scope,
                path: format!("/{CONTEXT_FIELD}/{item_index}/content/{index}/text"),
                open: candidate.open,
                close: candidate.close,
                identified: kinds.is_some(),
            });
        }
    }
    Ok(targets)
}

pub(crate) fn rewrite_git_context(
    text: &str,
    max_bytes: usize,
    edit: impl FnOnce(&mut Value) -> Result<usize, &'static str>,
) -> Result<Option<(String, usize)>, &'static str> {
    let document = parse_xml(text)?;
    let root = document.root_element();
    if !matches!(
        root.tag_name().name(),
        "external_codex_git_state" | "environment_context"
    ) {
        return Err("Desktop Git 包裹不匹配");
    }
    let nodes: Vec<_> = root
        .descendants()
        .filter(|node| {
            node.has_tag_name("git")
                && node
                    .parent()
                    .is_some_and(|p| p.has_tag_name("environment_context"))
        })
        .collect();
    if nodes.len() != 1 {
        return Err("Desktop Git 数据节点不明确");
    }
    let git = nodes[0];
    if git.children().any(|node| !node.is_text()) {
        return Err("Desktop Git 数据不是文本");
    }
    let raw: String = git.children().filter_map(|node| node.text()).collect();
    let mut value: Value = serde_json::from_str(&raw).map_err(|_| "Desktop Git JSON 无法解析")?;
    if !value.is_object() {
        return Err("Desktop Git JSON 必须是对象");
    }
    let count = edit(&mut value)?;
    if count > 0 {
        let range = git.range();
        let fragment = &text[range.clone()];
        let start = git
            .first_child()
            .ok_or("Desktop Git 数据为空")?
            .range()
            .start;
        let end = range.start + fragment.rfind("</").ok_or("Desktop Git 包裹无效")?;
        let encoded = serde_json::to_string(&value).map_err(|_| "Desktop Git JSON 无法编码")?;
        let escaped = encoded
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        if text.len() - (end - start) + escaped.len() > max_bytes {
            return Err("Desktop Git 编码结果超出大小限制");
        }
        let mut result = String::with_capacity(text.len() - (end - start) + escaped.len());
        result.push_str(&text[..start]);
        result.push_str(&escaped);
        result.push_str(&text[end..]);
        return Ok(Some((result, count)));
    }
    Ok(None)
}

pub(crate) fn parse_xml(text: &str) -> Result<roxmltree::Document<'_>, &'static str> {
    roxmltree::Document::parse_with_options(
        text,
        roxmltree::ParsingOptions {
            nodes_limit: 10_000,
            ..Default::default()
        },
    )
    .map_err(|_| "上下文 XML 无法解析或节点数量超限")
}
