//! 在指定 JSON 对象字段上编辑原始字节，保留未知字段、顺序与数字表达

use serde::{
    Deserialize, Deserializer,
    de::{MapAccess, Visitor},
};
use serde_json::value::RawValue;

pub(super) enum Edit {
    Keep,
    Remove,
    Replace(Box<RawValue>),
}

pub(super) fn edit_object(
    body: &RawValue,
    edit: impl FnMut(&str, &RawValue) -> Result<Edit, serde_json::Error>,
    append: Option<(&str, &RawValue)>,
) -> Result<Box<RawValue>, serde_json::Error> {
    edit_fields(body, serde_json::from_str(body.get())?, edit, append)
}

pub(super) fn edit_fields<'a>(
    body: &RawValue,
    Fields(fields): Fields<'_>,
    mut edit: impl FnMut(&str, &RawValue) -> Result<Edit, serde_json::Error>,
    append: impl IntoIterator<Item = (&'a str, &'a RawValue)>,
) -> Result<Box<RawValue>, serde_json::Error> {
    let json = body.get();
    let mut output = String::with_capacity(json.len());
    output.push('{');
    let mut cursor = 1;
    let mut retained = false;
    for (name, value) in fields {
        // RawValue 借自同一输入；位置由 serde JSON 解析器确定，不自行解析值或转码数字
        let start = value.get().as_ptr() as usize - json.as_ptr() as usize;
        let prefix = &json[cursor..start];
        cursor = start + value.get().len();
        let replacement = match edit(&name, value)? {
            Edit::Keep => None,
            Edit::Remove => continue,
            Edit::Replace(value) => Some(value),
        };
        let comma = (!retained)
            .then(|| prefix.bytes().position(|byte| !byte.is_ascii_whitespace()))
            .flatten()
            .filter(|&index| prefix.as_bytes()[index] == b',');
        if let Some(index) = comma {
            output.push_str(&prefix[..index]);
            output.push_str(&prefix[index + 1..]);
        } else {
            output.push_str(prefix);
        }
        output.push_str(replacement.as_deref().unwrap_or(value).get());
        retained = true;
    }
    for (name, value) in append {
        if retained {
            output.push(',');
        }
        retained = true;
        output.push_str(&serde_json::to_string(name)?);
        output.push(':');
        output.push_str(value.get());
    }
    output.push_str(&json[cursor..]);
    RawValue::from_string(output)
}

// 保留顺序和重复字段；身份字段的重复项也必须全部处理，不能被 Map 的最后值语义遗漏
pub(super) struct Fields<'a>(pub(super) Vec<(String, &'a RawValue)>);

impl<'de> Deserialize<'de> for Fields<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ObjectVisitor;
        impl<'de> Visitor<'de> for ObjectVisitor {
            type Value = Fields<'de>;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut fields = Vec::new();
                while let Some(name) = map.next_key()? {
                    fields.push((name, map.next_value()?));
                }
                Ok(Fields(fields))
            }
        }
        deserializer.deserialize_map(ObjectVisitor)
    }
}
