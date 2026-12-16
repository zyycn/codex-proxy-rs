//! Responses API Key 的 WebSocket 生成中断兼容

use gateway_core::engine::response_control::InFlightInterruptPolicy;

// 官方端点在生成期间收到 discard_partial_items 会返回 unsupported_native_inflight_message
// 并以 1008 关闭连接，无法事后恢复原响应；直连支持中断或能拒绝中断并保留原响应后移除此规则
pub(crate) fn responses_api_interrupt_policy(endpoint: &str) -> InFlightInterruptPolicy {
    if url::Url::parse(endpoint).is_ok_and(|url| {
        url.host_str() == Some("api.openai.com")
            && url.port().is_none()
            && url.path() == "/v1/responses"
    }) {
        InFlightInterruptPolicy::Reject
    } else {
        InFlightInterruptPolicy::Forward
    }
}
