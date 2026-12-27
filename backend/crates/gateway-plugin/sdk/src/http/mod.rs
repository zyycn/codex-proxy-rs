//! 入口快照、中间件和上游错误响应共享的 HTTP 字节合同

pub(crate) mod bytes;
pub(crate) mod pairs;

use serde::{Deserialize, Serialize};

/// 一个保留顺序与重复项的 HTTP header
///
/// Header 值可能包含不适合日志的客户端数据，因此故意不实现 `Debug`
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MiddlewareHeader {
    pub name: String,
    #[serde(with = "bytes")]
    pub value: Vec<u8>,
}
