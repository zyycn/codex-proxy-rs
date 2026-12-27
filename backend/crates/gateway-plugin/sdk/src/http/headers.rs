//! 入口快照和错误响应的紧凑头值表示，保留重复项与顺序

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::{MiddlewareHeader, bytes};

#[derive(Serialize)]
struct EncodedHeader<'a> {
    name: &'a str,
    #[serde(serialize_with = "bytes::serialize")]
    value: &'a [u8],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DecodedHeader {
    name: String,
    #[serde(deserialize_with = "bytes::deserialize")]
    value: Vec<u8>,
}

pub(crate) fn serialize<S: Serializer>(
    headers: &[MiddlewareHeader],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(headers.iter().map(|header| EncodedHeader {
        name: &header.name,
        value: &header.value,
    }))
}

pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<MiddlewareHeader>, D::Error> {
    Ok(Vec::<DecodedHeader>::deserialize(deserializer)?
        .into_iter()
        .map(|header| MiddlewareHeader {
            name: header.name,
            value: header.value,
        })
        .collect())
}
