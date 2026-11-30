//! 已识别的非 Codex 环境信息过滤；官方身份和会话规则由 transport 自身维护

use gateway_protocol::http::is_downstream_environment_request_header;

/// 调用方须传入 HeaderName 规范化后的小写名称
///
/// 此处的“官方”仅指 Codex Core/Desktop 发往 Codex 上游的请求协议，
/// 不包括整个 OpenAI SDK 生态
/// 名单中的字段可能是合法 HTTP 字段，
/// 过滤表示网关不继承下游环境，不代表官方服务端必然拒绝该字段
/// 按已知来源命名空间覆盖扩展；其他未知业务头不因源码中未出现而被过滤
pub(crate) fn is_non_codex_request_header(name: &str) -> bool {
    is_downstream_environment_request_header(name)
        // Codex 会话别名已提取为 session-id，不能作为跨 Provider 的环境头规则
        || name == "session_id"
}
