//! 跨协议 HTTP 头分类、响应关联与重试时间解析

/// 响应关联 ID 的头名与优先级沿用官方 Codex
pub const RESPONSE_REQUEST_ID_HEADERS: [&str; 4] = [
    "x-request-id",
    "x-oai-request-id",
    "x-openai-request-id",
    "x-ms-request-id",
];

/// 从各传输容器提供的可读 HTTP 头值中选取关联 ID，空值不阻止别名回退
pub fn preferred_response_request_id<'a>(
    mut header: impl FnMut(&str) -> Option<&'a str>,
) -> Option<&'a str> {
    RESPONSE_REQUEST_ID_HEADERS
        .iter()
        .find_map(|name| header(name).filter(|value| !value.trim().is_empty()))
}

/// 按媒体类型识别 SSE，忽略大小写和 charset 等参数
#[must_use]
pub fn is_event_stream(content_type: &str) -> bool {
    content_type
        .split(';')
        .next()
        .is_some_and(|media| media.trim().eq_ignore_ascii_case("text/event-stream"))
}

/// 上游可交给客户端的秒级与毫秒级重试等待头
pub const RETRY_AFTER_HEADERS: [&str; 2] = ["retry-after", "retry-after-ms"];

/// 解析 HTTP 和流内错误共用的 Retry-After，保留零延迟并向上取整剩余秒数
pub fn parse_retry_after_seconds(value: &str) -> Option<u64> {
    let now = std::time::SystemTime::now();
    let value = value.trim();
    if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
        return value.parse().ok();
    }
    let remaining = httpdate::parse_http_date(value)
        .ok()?
        .duration_since(now)
        .unwrap_or_default();
    Some(
        remaining
            .as_secs()
            .saturating_add(u64::from(remaining.subsec_nanos() != 0)),
    )
}

/// 判断小写请求头是否属于传输层管理的字段，不得作为业务扩展头透传
///
/// API 入站和 Provider 编码共用此分类；`Connection` 动态声明的逐跳头由入站额外剥离
/// 只用于请求方向，不影响上游响应中的代理诊断信息
#[must_use]
pub fn is_transport_managed_request_header(name: &str) -> bool {
    name.starts_with("sec-websocket-")
        || matches!(
            name,
            "connection"
                | "keep-alive"
                | "proxy-connection"
                | "proxy-authenticate"
                | "proxy-authorization"
                | "te"
                | "trailer"
                | "transfer-encoding"
                | "upgrade"
                | "host"
                | "content-length"
                // 请求实体与响应压缩能力属于各段 transport，不能继承下游协商
                | "content-encoding"
                | "accept-encoding"
                // 网关中间件也会生成该链路诊断 ID，不作为业务上下文转发
                | "x-request-id"
        )
}

/// 判断小写请求头是否描述下游反代、浏览器或 SDK 环境
///
/// 仅提供分类，由 Provider 决定是否过滤，不加入 API 的通用传输头过滤
/// 不包含厂商身份、会话别名或业务字段，也不检查请求正文
#[must_use]
pub fn is_downstream_environment_request_header(name: &str) -> bool {
    // 反代来源信息只描述客户端到网关这一段，cf-* 还可能携带 Access 认证
    name.starts_with("cf-")
        || name.starts_with("x-forwarded-")
        || matches!(
            name,
            "forwarded" | "via" | "cdn-loop" | "x-real-ip" | "true-client-ip"
        )
        // SDK、浏览器与页面来源不代表网关连接上游时的环境
        || name.starts_with("x-stainless-")
        || name.starts_with("sec-ch-ua")
        || name.starts_with("sec-fetch-")
        || matches!(name, "origin" | "referer")
}

/// 判断响应头是否满足 HTTP 传输和通用鉴权材料的转发边界
///
/// `connection_options` 来自同一响应的 `Connection` 字段，调用方应先按逗号拆分并
/// 转成小写
/// 此函数拒绝逐跳头、实体 framing 和通用认证材料
/// 平台专属账号身份由调用边界组合对应协议规则过滤
#[must_use]
pub fn response_header_is_forwardable(name: &str, connection_options: &[String]) -> bool {
    let name = name.trim().to_ascii_lowercase();
    if connection_options
        .iter()
        .any(|option| option.eq_ignore_ascii_case(&name))
        || name.starts_with("sec-websocket-")
    {
        return false;
    }

    !matches!(
        name.as_str(),
        "connection"
            | "keep-alive"
            | "proxy-connection"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "content-length"
            | "content-type"
            | "content-encoding"
            | "authorization"
            | "x-api-key"
            | "www-authenticate"
            | "authentication-info"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "proxy-authentication-info"
            | "cookie"
            | "cookie2"
            | "set-cookie"
            | "set-cookie2"
    )
}
