//! OpenAI 上下游协议差异与外部缺陷补偿的统一入口
//! 规则只处理请求事实；身份保护、会话状态和连接生命周期由对应职责模块维护

mod chat;
mod headers;
mod interrupt;
mod request;
mod search_history;
mod search_tools;

use gateway_core::engine::middleware::MiddlewareHeader;
use serde_json::{Map, Value};

pub(crate) use chat::{
    add_translated_fast_beta, normalize_translated_codex_service_tier,
    normalize_translated_tool_names, shorten_translated_call_ids,
};
pub(crate) use headers::is_non_codex_request_header;
pub(crate) use interrupt::responses_api_interrupt_policy;
pub(crate) use request::{
    OutboundInputEdits, normalize_codex_outbound_input, normalize_codex_request_body,
};
pub(crate) use search_tools::declares_hosted_search;

/// 选定 Codex/OAuth 上游后处理客户端正文兼容
pub(crate) fn normalize_selected_codex_downstream_body(
    body: &mut Map<String, Value>,
    responses_lite: bool,
    middleware_headers: &[MiddlewareHeader],
    request_id: &str,
) {
    request::normalize_non_codex_request_body(body);
    search_history::normalize_search_history(body, responses_lite, middleware_headers, request_id);
}
