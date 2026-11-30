//! 识别原生签名的已知封套，出站移除跨家族思考历史，兼容签名保持原样

use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::value::{RawValue, to_raw_value};
use std::borrow::Cow;

use super::json::{Edit, edit_object};

const SKIP: &str = "skip_thought_signature_validator";

fn family(model: &str) -> Option<&'static str> {
    ["claude", "gemini"].into_iter().find(|family| {
        model
            .strip_prefix(family)
            .is_some_and(|rest| rest.starts_with('-'))
    })
}

fn source(signature: &str) -> Option<&'static str> {
    // 预筛仅减少解码开销，来源由完整封套决定；不以首字母或密钥编号判定
    if !matches!(signature.as_bytes().first(), Some(b'C' | b'E' | b'Q')) {
        return None;
    }
    let mut decoded = STANDARD.decode(signature).ok()?;
    if decoded.first() == Some(&b'C') {
        decoded = STANDARD.decode(&decoded).ok()?;
    }
    // AGY CLI 1.5.18 实测：Claude 5.5 的 CAQS v4 封套包含 Google 通道、块类型和签名
    // 只读取封套元数据，不解密、校验或重编码其中的签名，不推断账号或项目兼容性
    if matches!(field(&decoded, 1), Some(Wire::Integer(4)))
        && matches!(field(&decoded, 3), Some(Wire::Integer(1)))
        && let Some(Wire::Bytes(container)) = field(&decoded, 2)
        && let Some(Wire::Bytes(channel)) = field(container, 1)
        && matches!(field(channel, 1), Some(Wire::Integer(_)))
        && matches!(field(channel, 2), Some(Wire::Integer(2)))
        && matches!(field(channel, 8), Some(Wire::Bytes(b"thinking")))
        && matches!(field(container, 5), Some(Wire::Bytes(signature)) if !signature.is_empty())
    {
        return Some("claude");
    }
    // Gemini 样本为独占的 2 → 1 字节字段，内部为 Tink 前缀和不透明密文
    let container = sole_bytes(&decoded, 2)?;
    let opaque = sole_bytes(container, 1)?;
    (opaque.len() >= 21 && opaque[0] == 1).then_some("gemini")
}

enum Wire<'a> {
    Integer(u64),
    Bytes(&'a [u8]),
    Fixed,
}

fn varint(input: &mut &[u8]) -> Option<u64> {
    let mut result = 0;
    for shift in (0..70).step_by(7) {
        let (&byte, rest) = input.split_first()?;
        *input = rest;
        if shift == 63 && byte > 1 {
            return None;
        }
        result |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return Some(result);
        }
    }
    None
}

fn next_field<'a>(input: &mut &'a [u8]) -> Option<(u64, Wire<'a>)> {
    let tag = varint(input)?;
    let number = tag >> 3;
    if number == 0 || number > 0x1fff_ffff {
        return None;
    }
    let wire = tag & 7;
    if wire == 0 {
        return Some((number, Wire::Integer(varint(input)?)));
    }
    let len = match wire {
        1 => 8,
        2 => usize::try_from(varint(input)?).ok()?,
        5 => 4,
        _ => return None,
    };
    let value = input.get(..len)?;
    *input = &input[len..];
    Some((
        number,
        if wire == 2 {
            Wire::Bytes(value)
        } else {
            Wire::Fixed
        },
    ))
}

fn field(mut input: &[u8], wanted: u64) -> Option<Wire<'_>> {
    let mut found = None;
    while !input.is_empty() {
        let (number, value) = next_field(&mut input)?;
        // 识别字段有歧义或封套截断时保持未知，交由上游处理
        if number == wanted && found.replace(value).is_some() {
            return None;
        }
    }
    found
}

fn sole_bytes(mut input: &[u8], wanted: u64) -> Option<&[u8]> {
    let (number, Wire::Bytes(value)) = next_field(&mut input)? else {
        return None;
    };
    (number == wanted && input.is_empty()).then_some(value)
}

#[derive(Deserialize)]
struct Content<'a> {
    #[serde(default, borrow)]
    role: Cow<'a, str>,
    #[serde(default, borrow)]
    parts: Vec<&'a RawValue>,
}

#[derive(Deserialize)]
struct Part<'a> {
    #[serde(default)]
    thought: Option<bool>,
    #[serde(default, rename = "thoughtSignature", alias = "thought_signature")]
    signature: Option<Cow<'a, str>>,
    #[serde(default, borrow, rename = "functionCall", alias = "function_call")]
    call: Option<&'a RawValue>,
}

pub(super) fn prepare_contents(
    contents: &RawValue,
    model: Option<&str>,
) -> Result<Edit, serde_json::Error> {
    // AGY CLI 1.5.18 的 OAuth 路径在跨家族时去掉思考历史，Gateway GenAI 路径却保留签名
    // 只清理可识别的异家族签名；计数和未知模型无需扫描历史，不增加会话缓存
    let Some(target) = model.and_then(family) else {
        return Ok(Edit::Keep);
    };
    let Ok(contents) = serde_json::from_str::<Vec<&RawValue>>(contents.get()) else {
        return Ok(Edit::Keep);
    };
    let prepared = contents
        .iter()
        .map(|content| prepare_content(content, target))
        .collect::<Result<Vec<_>, _>>()?;
    if prepared
        .iter()
        .all(|content| matches!(content, Some(Cow::Borrowed(_))))
    {
        return Ok(Edit::Keep);
    }
    let prepared: Vec<_> = prepared.into_iter().flatten().collect();
    to_raw_value(&prepared).map(Edit::Replace)
}

fn prepare_content<'a>(
    raw: &'a RawValue,
    target: &str,
) -> Result<Option<Cow<'a, RawValue>>, serde_json::Error> {
    let Ok(content) = serde_json::from_str::<Content<'_>>(raw.get()) else {
        return Ok(Some(Cow::Borrowed(raw)));
    };
    if content.role != "model" {
        return Ok(Some(Cow::Borrowed(raw)));
    }
    let Ok(parts) = content
        .parts
        .iter()
        .map(|part| serde_json::from_str::<Part<'_>>(part.get()))
        .collect::<Result<Vec<_>, _>>()
    else {
        return Ok(Some(Cow::Borrowed(raw)));
    };
    let signatures: Vec<_> = parts
        .iter()
        .map(|part| part.signature.as_deref().and_then(source))
        .collect();
    let foreign = |source: &Option<&str>| source.is_some_and(|source| source != target);
    if !signatures.iter().any(foreign) {
        return Ok(Some(Cow::Borrowed(raw)));
    }
    let strip_thoughts = parts
        .iter()
        .zip(&signatures)
        .all(|(part, signature)| part.signature.is_none() || foreign(signature));
    let mut first_call = true;
    let mut output = Vec::new();
    for ((raw, part), signature) in content.parts.iter().zip(parts).zip(&signatures) {
        let foreign = foreign(signature);
        let strip_thought = part.thought == Some(true) && (foreign || strip_thoughts);
        if strip_thought && part.call.is_none() {
            continue;
        }
        // 对齐官方 CLI 1.5.18 的 ccpa.BuildRequest：导入历史缺少签名时只标记首个工具调用
        let placeholder = target == "gemini"
            && first_call
            && part.call.is_some()
            && (part.signature.is_none() || foreign);
        if part.call.is_some() {
            first_call = false;
        }
        let replacement = placeholder.then(|| to_raw_value(SKIP)).transpose()?;
        if !foreign && !placeholder && !strip_thought {
            output.push(Cow::Borrowed(*raw));
            continue;
        }
        let part = edit_object(
            raw,
            |name, _| {
                Ok(
                    if (matches!(name, "thoughtSignature" | "thought_signature") && foreign)
                        || (name == "thought" && strip_thought)
                    {
                        Edit::Remove
                    } else {
                        Edit::Keep
                    },
                )
            },
            replacement
                .as_deref()
                .map(|signature| ("thoughtSignature", signature)),
        )?;
        // 只有签名的独立 part 在跨家族后不应变成无内容的对象
        if !foreign
            || !serde_json::from_str::<super::json::Fields<'_>>(part.get())?
                .0
                .is_empty()
        {
            output.push(Cow::Owned(part));
        }
    }
    if output.is_empty() {
        return Ok(None);
    }
    let parts = to_raw_value(&output)?;
    edit_object(
        raw,
        |name, _| {
            Ok(if name == "parts" {
                Edit::Replace(parts.clone())
            } else {
                Edit::Keep
            })
        },
        None,
    )
    .map(|content| Some(Cow::Owned(content)))
}
