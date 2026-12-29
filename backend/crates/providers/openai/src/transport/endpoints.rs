//! Codex 上游端点常量、基础地址校验与请求 URL 构造

pub const OFFICIAL_CODEX_BASE_URL: &str = "https://chatgpt.com/backend-api";

/// `/codex/responses`
pub const CODEX_RESPONSES_PATH: &str = "/codex/responses";
/// `/codex/images/generations`
pub const CODEX_IMAGE_GENERATIONS_PATH: &str = "/codex/images/generations";
/// `/codex/images/edits`
pub const CODEX_IMAGE_EDITS_PATH: &str = "/codex/images/edits";
/// 听写与账号接口共用 backend-api 根路径
pub(crate) const TRANSCRIBE_PATH: &str = "/transcribe";
/// `/codex/alpha/search`
pub const CODEX_ALPHA_SEARCH_PATH: &str = "/codex/alpha/search";
/// `/codex/realtime/calls`；语音通话 SDP 引导端点
pub const CODEX_REALTIME_CALLS_PATH: &str = "/codex/realtime/calls";
/// `/realtime/sd`；Skydive WebRTC SDP 信令根路径端点，不挂在 `/backend-api` 下
pub(crate) const SKYDIVE_REALTIME_SD_PATH: &str = "/realtime/sd";
/// `/conversation/voice/skydive/feedback/complete`；Skydive 通话结束反馈上报端点
pub(crate) const SKYDIVE_FEEDBACK_COMPLETE_PATH: &str =
    "/conversation/voice/skydive/feedback/complete";
/// `/tbo/primary`；Skydive 会话主配置预检端点
pub(crate) const SKYDIVE_TBO_PRIMARY_PATH: &str = "/tbo/primary";
/// `/wham/usage`；Skydive 实时配额与套餐状态预检端点
pub(crate) const SKYDIVE_WHAM_USAGE_PATH: &str = "/wham/usage";
/// `/v1/initialize`；Statsig 实验开关初始化端点，位于 `ab.chatgpt.com`
pub(crate) const SKYDIVE_STATSIG_INITIALIZE_URL: &str = "https://ab.chatgpt.com/v1/initialize";

/// 拼接完整 endpoint URL
pub fn endpoint_url(base_url: &str, endpoint_path: &str) -> String {
    format!(
        "{}/{}",
        base_url.trim_end_matches('/'),
        endpoint_path.trim_start_matches('/')
    )
}

/// 保留上游协议、主机、端口与自定义反代挂载前缀，仅剥离尾部的 `/backend-api` 或 `/v1`
pub(crate) fn origin_endpoint_url(base_url: &str, root_path: &str) -> Option<String> {
    let mut url = parse_upstream_base_url(base_url)?;
    let trimmed = url.path().trim_end_matches('/');
    let prefix = trimmed
        .strip_suffix("/backend-api")
        .or_else(|| trimmed.strip_suffix("/v1"))
        .unwrap_or(trimmed);
    let suffix = root_path.trim_start_matches('/');
    let next_path = if prefix.is_empty() {
        format!("/{suffix}")
    } else {
        format!("{prefix}/{suffix}")
    };
    url.set_path(&next_path);
    Some(url.to_string())
}

/// 共用上游地址格式校验；启动配置可在解析结果上施加更严格的传输约束
pub(crate) fn parse_upstream_base_url(value: &str) -> Option<url::Url> {
    let url = url::Url::parse(value).ok()?;
    (matches!(url.scheme(), "https" | "http")
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none())
    .then_some(url)
}

/// 返回与 base path 对应的唯一 usage endpoint
pub fn usage_endpoint_url(base_url: &str) -> String {
    account_endpoint_url(base_url, "usage")
}

/// Core backend-client 的两个官方路径风格，供所有账号接口共用
pub fn account_endpoint_url(base_url: &str, resource: &str) -> String {
    let prefix = if has_backend_api_base_path(base_url) {
        "wham"
    } else {
        "api/codex"
    };
    endpoint_url(base_url, &format!("{prefix}/{resource}"))
}

fn has_backend_api_base_path(base_url: &str) -> bool {
    reqwest::Url::parse(base_url).ok().is_some_and(|url| {
        url.path()
            .split('/')
            .any(|segment| segment == "backend-api")
    })
}
