//! 有界 JSON 字段选择器，仅支持成员、索引和单层通配

use serde_json::Value;

use super::{Budget, changes::Change};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Segment {
    Key(String),
    Index(usize),
    Wildcard,
}

pub(super) fn parse(source: &str) -> Result<Vec<Segment>, &'static str> {
    if source.len() > 1024 || !source.starts_with('$') {
        return Err("字段路径应以 $ 开头且不超过 1024 字节");
    }
    let mut rest = &source[1..];
    let mut segments = Vec::new();
    while !rest.is_empty() {
        if segments.len() == 16 {
            return Err("字段路径最多 16 层");
        }
        if let Some(tail) = rest.strip_prefix('.') {
            let end = tail.find(['.', '[']).unwrap_or(tail.len());
            let key = &tail[..end];
            segments.push(if key == "*" {
                Segment::Wildcard
            } else if !key.is_empty()
                && key
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
            {
                Segment::Key(key.to_owned())
            } else {
                return Err("成员名包含特殊字符时使用双引号键名");
            });
            rest = &tail[end..];
        } else if let Some(tail) = rest.strip_prefix('[') {
            if tail.starts_with('"') {
                let mut decoder = serde_json::Deserializer::from_str(tail).into_iter::<String>();
                let key = decoder
                    .next()
                    .and_then(Result::ok)
                    .ok_or("无效的双引号键名")?;
                rest = tail[decoder.byte_offset()..]
                    .strip_prefix(']')
                    .ok_or("字段路径缺少 ]")?;
                segments.push(Segment::Key(key));
            } else {
                let (value, tail) = tail.split_once(']').ok_or("字段路径缺少 ]")?;
                segments.push(if value == "*" {
                    Segment::Wildcard
                } else if !value.is_empty() && value.bytes().all(|c| c.is_ascii_digit()) {
                    Segment::Index(value.parse().map_err(|_| "数组索引超出范围")?)
                } else {
                    return Err("仅支持数组索引和 * 通配，不支持过滤表达式");
                });
                rest = tail;
            }
        } else {
            return Err("无效的字段路径");
        }
    }
    Ok(segments)
}

/// 只为命中的分支保留操作，未命中的大字段无需复制或序列化
pub(super) fn select(
    value: &Value,
    segments: &[Segment],
    budget: &mut Budget<'_>,
    apply: &mut impl FnMut(&Value, &mut Budget<'_>) -> Result<Option<Change>, &'static str>,
) -> Result<Option<Change>, &'static str> {
    budget.step()?;
    let Some((first, rest)) = segments.split_first() else {
        return apply(value, budget);
    };
    match (first, value) {
        (Segment::Key(key), Value::Object(object)) => {
            let Some(child) = object.get(key) else {
                return Ok(None);
            };
            Ok(select(child, rest, budget, apply)?
                .map(|change| Change::Members(vec![(key.clone(), change)])))
        }
        (Segment::Index(index), Value::Array(items)) => {
            let Some(child) = items.get(*index) else {
                return Ok(None);
            };
            Ok(select(child, rest, budget, apply)?
                .map(|change| Change::Items(vec![(*index, change)])))
        }
        (Segment::Wildcard, Value::Object(object)) => {
            let mut changes = Vec::new();
            for (key, child) in object {
                if let Some(change) = select(child, rest, budget, apply)? {
                    changes.push((key.clone(), change));
                }
            }
            Ok((!changes.is_empty()).then_some(Change::Members(changes)))
        }
        (Segment::Wildcard, Value::Array(items)) => {
            let mut changes = Vec::new();
            for (index, child) in items.iter().enumerate().rev() {
                if let Some(change) = select(child, rest, budget, apply)? {
                    changes.push((index, change));
                }
            }
            Ok((!changes.is_empty()).then_some(Change::Items(changes)))
        }
        _ => Err("目标结构不符合字段路径"),
    }
}
