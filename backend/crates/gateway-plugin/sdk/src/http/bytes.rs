//! HTTP 字节嵌入 JSON 时统一使用标准 Base64，避免创建逐字节 JSON 数组

use base64::{Engine as _, display::Base64Display, engine::general_purpose::STANDARD};
use serde::{Deserialize, Deserializer, Serializer, de};

pub(crate) fn serialize<S: Serializer>(value: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
    // 直接写入序列化器，避免额外分配 base64 字符串
    serializer.collect_str(&Base64Display::new(value, &STANDARD))
}

pub(crate) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
    struct ValueVisitor;

    impl de::Visitor<'_> for ValueVisitor {
        type Value = Vec<u8>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("base64-encoded bytes")
        }

        fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
            let mut bytes = Vec::new();
            let capacity = base64::decoded_len_estimate(value.len());
            bytes.try_reserve_exact(capacity).map_err(E::custom)?;
            bytes.resize(capacity, 0);
            let length = STANDARD
                .decode_slice(value, &mut bytes)
                .map_err(E::custom)?;
            bytes.truncate(length);
            Ok(bytes)
        }
    }

    deserializer.deserialize_str(ValueVisitor)
}

pub(crate) fn serialize_optional<S: Serializer>(
    value: &Option<Vec<u8>>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match value {
        Some(bytes) => serialize(bytes, serializer),
        None => serializer.serialize_none(),
    }
}

pub(crate) fn deserialize_optional<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<u8>>, D::Error> {
    #[derive(Deserialize)]
    struct Encoded(#[serde(deserialize_with = "deserialize")] Vec<u8>);
    Ok(Option::<Encoded>::deserialize(deserializer)?.map(|value| value.0))
}
