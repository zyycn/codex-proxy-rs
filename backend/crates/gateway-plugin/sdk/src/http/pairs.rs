//! 受管 HTTP 和上游适配器以有序二元组传递头部，值沿用统一的字节编码

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::bytes;

pub(crate) fn serialize<S: Serializer>(
    headers: &[(String, Vec<u8>)],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    #[derive(Serialize)]
    struct Pair<'a>(
        &'a str,
        #[serde(serialize_with = "bytes::serialize")] &'a [u8],
    );

    serializer.collect_seq(headers.iter().map(|(name, value)| Pair(name, value)))
}

pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<(String, Vec<u8>)>, D::Error> {
    #[derive(Deserialize)]
    struct Pair(
        String,
        #[serde(deserialize_with = "bytes::deserialize")] Vec<u8>,
    );

    Ok(Vec::<Pair>::deserialize(deserializer)?
        .into_iter()
        .map(|Pair(name, value)| (name, value))
        .collect())
}
