//! 模型请求终态的诊断存储格式，SQL 只查询续写关联所需的轮次摘要

use gateway_core::diagnostics::MAX_TRACE_SNAPSHOT_BYTES;
use serde::Deserialize;
use serde_json::Value;

use super::{StoreResult, invalid};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct DiagnosticTrace {
    pub(super) turn_hash: Option<String>,
    pub(super) compressed: Option<Vec<u8>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Lookup {
    turn_hash: Option<String>,
}

impl DiagnosticTrace {
    pub(super) fn encode(text: &str) -> StoreResult<Self> {
        if text.len() > MAX_TRACE_SNAPSHOT_BYTES || !text.trim_ascii_start().starts_with('{') {
            return Err(invalid(
                "diagnostic trace must be a JSON object within the snapshot size limit",
            ));
        }
        // 跳过事件树的值构造，压缩直接使用 Core 已校验预算的原文
        let lookup: Lookup = serde_json::from_str(text)
            .map_err(|source| invalid("invalid diagnostic trace").with_source(source))?;
        // 压缩异常时仍保留续写关联和终态计费，缺失的诊断不另存一份原文
        let compressed = zstd::bulk::compress(text.as_bytes(), 1)
            .inspect_err(|error| tracing::warn!(%error, "failed to compress diagnostic trace"))
            .ok();
        Ok(Self {
            turn_hash: lookup.turn_hash,
            compressed,
        })
    }

    pub(in crate::postgres) fn decode(bytes: &[u8]) -> StoreResult<Value> {
        let text = zstd::bulk::decompress(bytes, MAX_TRACE_SNAPSHOT_BYTES)
            .map_err(|source| invalid("invalid compressed diagnostic trace").with_source(source))?;
        let value: Value = serde_json::from_slice(&text)
            .map_err(|source| invalid("invalid diagnostic trace").with_source(source))?;
        if !value.is_object() {
            return Err(invalid("diagnostic trace must be a JSON object"));
        }
        Ok(value)
    }
}
