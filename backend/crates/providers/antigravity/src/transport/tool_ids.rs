//! 为 Claude 原生生成补齐能唯一配对的工具 ID，保留其余原始 JSON 字节

use std::{borrow::Cow, collections::BTreeMap};

use serde::{Deserialize, Deserializer};
use serde_json::value::RawValue;

#[derive(Deserialize)]
struct Request<'a> {
    #[serde(default, borrow)]
    contents: Vec<Content<'a>>,
}

#[derive(Deserialize)]
struct Content<'a> {
    #[serde(borrow)]
    role: Cow<'a, str>,
    #[serde(default, borrow)]
    parts: Vec<&'a RawValue>,
}

#[derive(Deserialize)]
struct Part<'a> {
    #[serde(default, borrow, alias = "functionCall")]
    function_call: Option<&'a RawValue>,
    #[serde(default, borrow, alias = "functionResponse")]
    function_response: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct Function<'a> {
    #[serde(borrow)]
    name: Cow<'a, str>,
    #[serde(default, borrow, deserialize_with = "present_id")]
    id: Option<&'a RawValue>,
}

// null、空串和非字符串 ID 仍由上游校验，不能把已提供的字段当作缺失再插入
fn present_id<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<&'de RawValue>, D::Error> {
    <&RawValue>::deserialize(deserializer).map(Some)
}

struct Tool<'a> {
    raw: &'a RawValue,
    part: usize,
    name: Cow<'a, str>,
    id: Option<Cow<'a, str>>,
}

fn tools<'a>(content: &Content<'a>) -> Option<Vec<Tool<'a>>> {
    let mut tools = Vec::new();
    for (part, raw) in content.parts.iter().enumerate() {
        let part_view: Part<'_> = serde_json::from_str(raw.get()).ok()?;
        let raw = match (
            content.role.as_ref(),
            part_view.function_call,
            part_view.function_response,
        ) {
            ("model", Some(call), None) => call,
            ("user", None, Some(response)) => response,
            (_, None, None) => continue,
            _ => return None,
        };
        let function: Function<'_> = serde_json::from_str(raw.get()).ok()?;
        let id = function
            .id
            .map(|id| serde_json::from_str::<Cow<'_, str>>(id.get()))
            .transpose()
            .ok()?;
        if function.name.is_empty() || id.as_ref().is_some_and(|id| id.is_empty()) {
            return None;
        }
        tools.push(Tool {
            raw,
            part,
            name: function.name,
            id,
        });
    }
    Some(tools)
}

#[derive(Default)]
struct Pair {
    call: Option<usize>,
    response: Option<usize>,
    ambiguous: bool,
}

pub(super) fn repair(body: Box<RawValue>) -> Result<Box<RawValue>, serde_json::Error> {
    // AGY CLI 1.5.20 的 convertToVertexV1 清空两侧 ID，见 #807
    // https://github.com/zyycn/codex-proxy-rs/issues/807
    // 客户端恢复保留 ID 后移除此补偿；不为格式错误或有歧义的历史猜测关联
    let Ok(request) = serde_json::from_str::<Request<'_>>(body.get()) else {
        return Ok(body);
    };
    let Some(turns) = request
        .contents
        .iter()
        .map(tools)
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(body);
    };
    if turns.iter().flatten().all(|tool| tool.id.is_some()) {
        return Ok(body);
    }
    let mut ids = BTreeMap::<Cow<'_, str>, usize>::new();
    for id in turns.iter().flatten().filter_map(|tool| tool.id.as_deref()) {
        *ids.entry(Cow::Borrowed(id)).or_default() += 1;
    }
    let mut insertions = BTreeMap::new();
    for (turn, contents) in request.contents.windows(2).enumerate() {
        if contents[0].role != "model" || contents[1].role != "user" {
            continue;
        }
        let calls = &turns[turn];
        let responses = &turns[turn + 1];
        let mut pairs = BTreeMap::<&str, Pair>::new();
        for (index, call) in calls.iter().enumerate() {
            let pair = pairs.entry(&call.name).or_default();
            pair.ambiguous |= pair.call.replace(index).is_some();
        }
        for (index, response) in responses.iter().enumerate() {
            let pair = pairs.entry(&response.name).or_default();
            pair.ambiguous |= pair.response.replace(index).is_some();
        }
        for pair in pairs.values().filter(|pair| !pair.ambiguous) {
            let (Some(call), Some(response)) = (pair.call, pair.response) else {
                continue;
            };
            let (call, response) = (&calls[call], &responses[response]);
            let id = match (call.id.as_deref(), response.id.as_deref()) {
                (Some(_), Some(_)) => continue,
                (Some(id), None) | (None, Some(id)) => {
                    if ids.get(id) != Some(&1) {
                        continue;
                    }
                    id.to_owned()
                }
                (None, None) => {
                    // 轮次与 part 位置使追加历史和重试保持稳定；同时避开客户端已有 ID
                    let mut id = format!("toolu_cpr_{turn}_{}", call.part);
                    while ids.contains_key(id.as_str()) {
                        id.push('_');
                    }
                    id
                }
            };
            ids.insert(Cow::Owned(id.clone()), 2);
            let insertion = format!(",\"id\":{}", serde_json::to_string(&id)?);
            for tool in [call, response]
                .into_iter()
                .filter(|tool| tool.id.is_none())
            {
                // RawValue 来自同一正文，插入点由解析器确定，不重编码参数、结果或签名
                let end = tool.raw.get().as_ptr() as usize - body.get().as_ptr() as usize
                    + tool.raw.get().len()
                    - 1;
                insertions.insert(end, insertion.clone());
            }
        }
    }
    if insertions.is_empty() {
        return Ok(body);
    }
    let mut output = String::with_capacity(body.get().len());
    let mut cursor = 0;
    for (position, insertion) in insertions {
        output.push_str(&body.get()[cursor..position]);
        output.push_str(&insertion);
        cursor = position;
    }
    output.push_str(&body.get()[cursor..]);
    RawValue::from_string(output)
}
