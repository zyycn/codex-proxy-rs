//! Codex credential 领域导出

mod account_request;
mod admin;
mod affinity;
mod api_key;
mod catalog;
mod codec;
mod cookie;
mod devices;
mod eligibility;
pub(crate) use devices::CodexCredentialDevicesService;
mod oauth;
mod profile_statistics;
mod quota;
mod recovery_feedback;
mod recovery_log;
mod refresh;
mod repository;
mod scheduling_projection;
mod selector;
pub mod token_client;
mod transport;
mod types;

pub(crate) use affinity::{
    CodexSessionAffinity, SESSION_AFFINITY_TIMEOUT, derive_cache_preference,
    derive_chat_session_affinity, derive_codex_cyber_policy_session_key,
    derive_codex_endpoint_session_affinity, derive_codex_session_affinity,
    derive_codex_transport_key, derive_endpoint_affinity_with_headers,
    derive_live_session_affinity, derive_messages_session_affinity,
    derive_skydive_session_affinity, derive_turn_alias, opaque_affinity_key, root_session_affinity,
    session_affinity_with_headers,
};
pub(crate) use eligibility::{CodexSelectionModel, MediaAccess};
pub(crate) use oauth::oauth_owner_ref;
pub(crate) use types::parse_access_token_expiration;

pub(crate) use crate::CODEX_AUTHENTICATION_KIND_API_KEY;

pub use api_key::{
    ApiKeyAuthentication, ApiKeyConfiguration, ApiKeyCredentialData, ApiKeyProtocol,
};

pub use admin::{
    CodexCprExportDocument, CodexCredentialAdmin, CodexCredentialAdminError,
    CodexCredentialAdminService, ImportCodexOAuthCredential, PreparedCodexAccountImport,
    PreparedCodexCredentialRotation, PreparedCodexCredentialRotationGuard,
};
pub use catalog::{
    CodexAccountCatalog, CodexCatalogScope, CodexCredentialCatalogError,
    CodexCredentialCatalogService, CodexCredentialCatalogSnapshot,
};
pub use codec::{
    CodexCredentialCodec, CodexCredentialDataError, CodexRuntimeAuthentication,
    CodexRuntimeCredential,
};
pub use cookie::{CodexCookiePolicy, CookiePolicyError};
pub use oauth::{
    CodexOAuthAdmin, CodexOAuthAdminError, CodexOAuthAdminService, CodexOAuthAuthorizationStarted,
    CodexOAuthPendingClaimOutcome, CodexOAuthPendingStore, CodexOAuthPendingStoreError,
    CodexPendingAuthorization, CompleteCodexOAuthAuthorization, CompletedCodexOAuthAuthorization,
    CompletedCodexOAuthCredential, StartCodexOAuthAuthorization, StoredCodexPendingAuthorization,
};
pub use profile_statistics::{
    CodexCredentialProfileService, CodexProfileAvatarError, CodexProfileStatisticsError,
};
pub use quota::{
    CodexAccountQuotaSnapshot, CodexCredentialQuotaError, CodexCredentialQuotaService,
    CodexInitialSyncDelays, CodexQuotaFact, CodexQuotaRefreshPolicy, CodexQuotaSyncSummary,
    CodexQuotaWindow, CodexQuotaWindowKind, CodexQuotaWindowRole, CodexResetCreditsError,
    parse_codex_quota_usage,
};
pub(crate) use quota::{
    DEFAULT_RATE_LIMIT_COOLDOWN, observed_quota_window, response_used_quota_credits,
};
pub use refresh::{
    CodexCredentialRefreshError, CodexCredentialRefreshOutcome, CodexCredentialRefreshService,
    DueCodexCredential,
};
pub use repository::{CodexCredentialRepository, CredentialRepositoryError};
pub use selector::{
    CloudflareCookieSnapshot, CodexAccountFailure, CodexCredentialLease, CodexCredentialSelector,
    CredentialSelectionError, SelectCodexCredential,
};
pub(crate) use selector::{
    CodexCyberPolicyScope, GenerationConstraints, PreLeaseAccountCheck,
    SelectCodexProviderEndpointCredential,
};
pub use transport::ResponsesTransport;
pub use types::{
    CODEX_AUTHENTICATION_KIND_OAUTH, CodexAccountProfile, CodexCookie, CodexCookieCaptureOutcome,
    CodexCredentialData, CodexCredentialPrincipal, CodexOAuthCredentialData, CodexOAuthSecret,
    RuntimeCodexCookie,
};

mod diagnostics;

/// 直连资格由 Provider 拥有，执行快照与只读导出使用同一判断
pub(crate) fn is_direct_account_kind(authentication_kind: &str) -> bool {
    authentication_kind == CODEX_AUTHENTICATION_KIND_OAUTH
}
