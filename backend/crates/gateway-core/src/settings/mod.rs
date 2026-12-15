//! 运行设置的纯值、校验与编译结果

pub(crate) mod compiled;
mod openai;
pub mod privacy;
pub mod prompt_rewrite;
pub mod request_profiles;
mod values;
mod websocket;
pub use openai::{OpenAiRequestCountry, OpenAiRequestSettings};
pub use values::{
    SettingsValues, client_min_versions, response_body_limit, validate_request_limits,
};
pub use websocket::{
    DEFAULT_CHAT_COMPLETIONS_INCREMENTAL_MIN_BYTES, MAX_CHAT_COMPLETIONS_INCREMENTAL_MIN_BYTES,
    OpenAiWebSocketPoolSettings,
};

/// 首次选号、同号业务重试和重选账号共享的单请求路由尝试上限
pub(crate) const MAX_REQUEST_ATTEMPTS: u32 = 32;

#[derive(Debug, thiserror::Error)]
#[error("request settings are invalid")]
pub struct InvalidSettings;
