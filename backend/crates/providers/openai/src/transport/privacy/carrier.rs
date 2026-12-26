//! 对独立 metadata 副本及已识别自动上下文进行解码、改写与原位写回

use gateway_core::settings::privacy::{PrivacyScope, PrivacyTextTarget};
use reqwest::header::{HeaderMap, HeaderValue};
use serde_json::Value;

use super::{
    Budget,
    changes::{BodyChanges, Change},
    rule::CompiledStep,
    selector::Segment,
};
use crate::automatic_context::{is_complete, locate_contexts, parse_xml, rewrite_git_context};

const METADATA_KEYS: &[&str] = &["turnMetadata", "turn_metadata", "x-codex-turn-metadata"];

pub(super) fn affects_contexts(step: &CompiledStep) -> bool {
    step.rule.scope == PrivacyScope::RequestBody
        && !matches!(step.path.first(), Some(Segment::Key(key)) if key != crate::automatic_context::CONTEXT_FIELD)
}

pub(super) fn prepare(
    rule: &CompiledStep,
    body: Option<&Value>,
    headers: &mut HeaderMap,
    turn_metadata: &mut Option<String>,
    changes: &mut BodyChanges,
    contexts: &mut Option<Vec<PrivacyTextTarget>>,
    budget: &mut Budget<'_>,
) -> Result<usize, &'static str> {
    match rule.rule.scope {
        PrivacyScope::TurnMetadata => {
            let mut count = 0;
            if let Some(raw) = turn_metadata
                && let Some((matches, next)) = metadata(rule, raw, budget)?
            {
                *raw = next;
                count += matches;
            }
            for (name, value) in headers.iter_mut() {
                if name == "x-codex-turn-metadata" {
                    let raw = std::str::from_utf8(value.as_bytes())
                        .map_err(|_| "metadata 请求头编码无效")?;
                    if let Some((matches, next)) = metadata(rule, raw, budget)? {
                        *value =
                            HeaderValue::from_str(&next).map_err(|_| "metadata 请求头编码无效")?;
                        count += matches;
                    }
                }
            }
            if let Some(body) = body {
                count += metadata_fields(rule, body, changes, budget)?;
            }
            Ok(count)
        }
        PrivacyScope::DesktopGitContext | PrivacyScope::EnvironmentText => {
            let Some(body) = body else {
                return Ok(0);
            };
            apply_contexts(contexts, rule, body, changes, budget)
        }
        PrivacyScope::RequestBody => {
            let Some(body) = body else {
                return Ok(0);
            };
            let mut count = 0;
            if let Some(change) = rule.select(body, budget, &mut count)? {
                changes.push(String::new(), change);
            }
            Ok(count)
        }
        PrivacyScope::RequestHeader => {
            let name = reqwest::header::HeaderName::from_bytes(rule.rule.selector.as_bytes())
                .map_err(|_| "请求头名称无效")?;
            let mut items = headers
                .get_all(&name)
                .iter()
                .map(|value| {
                    std::str::from_utf8(value.as_bytes())
                        .map(|s| Value::String(s.to_owned()))
                        .map_err(|_| "目标请求头不是文本")
                })
                .collect::<Result<Vec<_>, _>>()?;
            if items.is_empty() {
                return Ok(0);
            }
            let mut count = 0;
            for index in (0..items.len()).rev() {
                // 复用同一目标执行器，删除根标记只在请求头承载点解释
                match rule.select(&items[index], budget, &mut count)? {
                    Some(Change::Remove) => {
                        items.remove(index);
                    }
                    Some(mut change) => change.swap(&mut items[index]),
                    None => {}
                }
            }
            if count == 0 {
                return Ok(0);
            }
            headers.remove(&name);
            for value in items {
                let value = HeaderValue::from_bytes(
                    value.as_str().ok_or("请求头只能保存字符串")?.as_bytes(),
                )
                .map_err(|_| "替换结果不能作为请求头")?;
                // WS opening 会忽略不能转为 ASCII 文本的头，预览应提前暴露这个失败
                value
                    .to_str()
                    .map_err(|_| "替换结果必须是 ASCII 请求头值")?;
                headers.append(name.clone(), value);
            }
            Ok(count)
        }
    }
}

fn metadata_fields(
    rule: &CompiledStep,
    body: &Value,
    changes: &mut BodyChanges,
    budget: &mut Budget<'_>,
) -> Result<usize, &'static str> {
    let mut count = 0;
    for prefix in ["", "/client_metadata"] {
        for key in METADATA_KEYS {
            let path = format!("{prefix}/{key}");
            let Some(value) = body.pointer(&path) else {
                continue;
            };
            match value {
                Value::String(raw) => {
                    if let Some((matches, next)) = metadata(rule, raw, budget)? {
                        changes.push(path, Change::Replace(Value::String(next)));
                        count += matches;
                    }
                }
                Value::Object(_) => {
                    if let Some(change) = rule.select(value, budget, &mut count)? {
                        changes.push(path, change);
                    }
                }
                _ => return Err("metadata 必须是 JSON 对象或编码后的字符串"),
            }
        }
    }
    Ok(count)
}

fn metadata(
    rule: &CompiledStep,
    raw: &str,
    budget: &mut Budget<'_>,
) -> Result<Option<(usize, String)>, &'static str> {
    budget.text(raw)?;
    let mut value: Value = serde_json::from_str(raw).map_err(|_| "metadata JSON 无法解析")?;
    if !value.is_object() {
        return Err("metadata 必须是对象");
    }
    let count = rule.apply_decoded(&mut value, budget)?;
    if count > 0 {
        let encoded = crate::transport::request::serialize_ascii_turn_metadata(&value)
            .ok_or("metadata 无法编码")?;
        if encoded.len() > super::MAX_VALUE_BYTES {
            return Err("metadata 编码结果超出大小限制");
        }
        return Ok(Some((count, encoded)));
    }
    Ok(None)
}

fn apply_contexts(
    contexts: &mut Option<Vec<PrivacyTextTarget>>,
    rule: &CompiledStep,
    body: &Value,
    changes: &mut BodyChanges,
    budget: &mut Budget<'_>,
) -> Result<usize, &'static str> {
    let targets = match contexts {
        Some(targets) => targets,
        None => contexts.insert(locate_contexts(body, || budget.check_cancelled())?),
    };
    let mut count = 0;
    for target in targets
        .iter()
        .filter(|target| target.scope == rule.rule.scope)
    {
        budget.step()?;
        // 索引只缓存位置，每步仍校验当前文本的包裹是否完整
        let text = body
            .pointer(&target.path)
            .and_then(Value::as_str)
            .ok_or("上下文文本不存在")?;
        if !is_complete(target, text) {
            if target.identified {
                return Err("已识别上下文不完整，可能已被截断");
            }
            continue;
        }
        budget.text(text)?;
        let (next, matches) = if target.scope == PrivacyScope::DesktopGitContext {
            budget.step()?;
            let Some(result) = rewrite_git_context(text, super::MAX_VALUE_BYTES, |value| {
                rule.apply_decoded(value, budget)
            })?
            else {
                continue;
            };
            result
        } else {
            environment(rule, text, budget)?
        };
        if matches > 0 {
            changes.push(target.path.clone(), Change::Replace(Value::String(next)));
        }
        count += matches;
    }
    Ok(count)
}

fn environment(
    rule: &CompiledStep,
    text: &str,
    budget: &mut Budget<'_>,
) -> Result<(String, usize), &'static str> {
    let before = xml_shape(text, budget)?;
    let mut value = Value::String(text.to_owned());
    let count = rule.apply_decoded(&mut value, budget)?;
    let Value::String(result) = value else {
        return Err("环境上下文必须是文本");
    };
    if xml_shape(&result, budget)? != before {
        return Err("替换不能改变环境上下文包裹结构");
    }
    Ok((result, count))
}

fn xml_shape(text: &str, budget: &mut Budget<'_>) -> Result<Vec<(String, usize)>, &'static str> {
    let document = parse_xml(text)?;
    let mut shape = Vec::new();
    for node in document.descendants().filter(|node| node.is_element()) {
        budget.step()?;
        let depth = node.ancestors().take(65).count();
        if depth > 64 {
            return Err("上下文 XML 嵌套超过 64 层");
        }
        shape.push((node.tag_name().name().to_owned(), depth));
    }
    Ok(shape)
}
