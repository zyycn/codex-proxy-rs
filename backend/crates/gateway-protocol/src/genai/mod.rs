//! Google 原生生成协议的请求与响应事实

mod request;
mod response;

pub use request::is_standalone_web_search;
pub(crate) use request::{request_facts, thinking_level};
pub use response::{
    GenerateContentObservation, GenerationFinish, UsageMetadata, has_finish_signal,
    primary_text_parts,
};

/// Google 原生请求与响应使用同一 wire 标识
pub const GENAI_PROTOCOL: &str = "genai";

/// Google 原生请求使用的 API Key 头
pub const API_KEY_HEADER: &str = "x-goog-api-key";

mod tokens;
pub use tokens::{CountTokensError, count_tokens_request, into_count_tokens_request};
