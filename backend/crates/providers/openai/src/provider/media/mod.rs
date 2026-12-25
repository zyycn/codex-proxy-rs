//! 直传与 MCP 共用的媒体入口，账号资格、工具白名单和资源校验分开维护

mod allowlist;
mod discovery;
mod files;
mod policy;
mod request;
mod sound;

use super::{ProviderError, ProviderErrorKind, UpstreamSendState, provider_error};
pub(super) use request::MediaRequest;

fn invalid() -> ProviderError {
    ProviderError::invalid_request("Invalid media file or tool arguments.")
        .with_request_details("invalid_video_request", None)
}

fn protocol() -> ProviderError {
    provider_error(ProviderErrorKind::Protocol, UpstreamSendState::Sent).with_retry_prohibited()
}
