//! Codex HTTP/SSE/WebSocket 上游 transport

pub mod canonical;
pub mod catalog;
pub mod client;
pub(crate) mod connection;
mod correlation;
pub use correlation::CorrelationScope;
mod edits;
pub(crate) use correlation::{replace_body_fragment, scope_body_id, scope_mcp_metadata};
pub mod diagnostics;
pub mod endpoints;
pub mod headers;
mod outbound;
pub mod profile_avatar;
pub mod profile_statistics;
pub mod protocol;
pub mod request;
pub mod reset_credits;
mod response_meta;
mod response_stream;
pub(crate) use response_meta::ModelRefreshHint;
pub(crate) use response_stream::ResponseChunk;
pub(crate) mod routing_affinity;
pub(crate) mod session;
pub mod subscription;
pub(crate) use endpoints::{
    SKYDIVE_FEEDBACK_COMPLETE_PATH, SKYDIVE_REALTIME_SD_PATH, SKYDIVE_STATSIG_INITIALIZE_URL,
    SKYDIVE_TBO_PRIMARY_PATH, SKYDIVE_WHAM_USAGE_PATH, TRANSCRIBE_PATH, parse_upstream_base_url,
};
pub mod tls;
pub mod usage;
pub mod websocket;

pub use self::{
    canonical::{CodexCanonicalDecoder, CodexCanonicalError},
    catalog::{
        CodexCatalogCapabilities, CodexCatalogCapabilityEvidence, CodexCatalogLimits,
        CodexCatalogMetadata, CodexCatalogModel, CodexCatalogVisibility, CodexModelCatalogError,
        CodexModelCatalogSnapshot, parse_codex_model_catalog,
    },
    client::CodexLiveCallResponse,
    client::{
        CodexAccountSelectionTelemetry, CodexBackendClient, CodexBackendSseStream,
        CodexBackendStreamingResponse, CodexBackendTransport, CodexClientError, CodexClientResult,
        CodexRateLimitUpdates, CodexRequestContext, CodexResponseMetadataUpdates,
        CodexTransportDecision, CodexTransportMetrics, build_reqwest_client,
    },
    diagnostics::{CodexUpstreamDiagnostics, CodexUpstreamSendPhase},
    endpoints::{
        CODEX_ALPHA_SEARCH_PATH, CODEX_IMAGE_EDITS_PATH, CODEX_IMAGE_GENERATIONS_PATH,
        CODEX_REALTIME_CALLS_PATH, CODEX_RESPONSES_PATH, endpoint_url, usage_endpoint_url,
    },
    headers::build_codex_model_headers,
    profile_avatar::{
        CodexProfileAvatar, CodexProfileAvatarFetchError, CodexProfileAvatarStreamError,
    },
    profile_statistics::{
        CodexProfileActivityInsights, CodexProfileDailyUsage, CodexProfileInvocation,
        CodexProfileStatistics, CodexProfileStatisticsSummary,
        MAX_CODEX_PROFILE_STATISTICS_BODY_BYTES,
    },
    request::{CodexRequestEncodeError, encode_generate_request},
    reset_credits::{
        CodexRateLimitResetCredit, CodexRateLimitResetCredits,
        CodexRateLimitResetCreditsConsumeResult, MAX_CODEX_RESET_CREDITS_BODY_BYTES,
    },
    response_meta::{CodexRateLimitObservation, CodexResponseMetadata},
    usage::MAX_CODEX_USAGE_BODY_BYTES,
    websocket::{
        CodexWebSocketPool, CodexWebSocketPoolConfig, CodexWebSocketPoolKey, WebSocketPoolDecision,
    },
};

pub(crate) mod devices;
pub mod privacy;
