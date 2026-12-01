//! 官方推理端点与 API Key 前缀校验

pub const XAI_PROVIDER_NAME: &str = "xai";
pub const GROK_CLI_BASE_URL: &str = "https://cli-chat-proxy.grok.com/v1";
pub const GROK_RESPONSES_URL: &str = "https://cli-chat-proxy.grok.com/v1/responses";

/// 管理员给出的地址是 API 前缀，保留路径且不猜测或补齐版本号
pub(crate) fn api_base_url(value: &str) -> Option<url::Url> {
    if value.len() > 2048 || value.chars().any(char::is_control) {
        return None;
    }
    let mut url = url::Url::parse(value).ok()?;
    let path = url.path().trim_end_matches('/').to_owned();
    url.set_path(&path);
    (matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none())
    .then_some(url)
}

pub(crate) fn api_endpoint(base_url: &url::Url, operation: &str) -> url::Url {
    let mut endpoint = base_url.clone();
    endpoint.set_path(&format!(
        "{}/{operation}",
        base_url.path().trim_end_matches('/')
    ));
    endpoint
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrokProviderTransport {
    HttpSse,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GrokProviderConfigError {
    #[error("official Grok Build Responses URL is invalid")]
    InvalidResponsesUrl,
}
