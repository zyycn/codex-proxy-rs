//! OpenAI 账号选择与反馈共用的服务、会话范围和错误合同

mod feedback;
mod scheduling;

use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use gateway_core::account::{AccountFeedbackStats, CredentialRevision, ProviderAccountId};
use gateway_core::concurrency::{ConcurrencyWaitQueue, QueueRejection};
use gateway_core::error::ErrorSource;
use gateway_core::provider_ports::{
    ProviderConcurrencyPool, ProviderCooldownPort, ProviderLeasePort, ProviderSessionAffinityKey,
    ProviderSessionAffinityPort, ProviderSessionExclusionPort, ProviderSessionExclusions,
    ProviderStoreError,
};
use gateway_core::routing::ProviderKind;
use thiserror::Error;

use super::api_key::ApiKeyProtocol;
use super::catalog::CodexCredentialCatalogService;
use super::cookie::CodexCookiePolicy;
use super::quota::CodexCredentialQuotaService;
use super::recovery_feedback::RecoveryFeedback;
use super::repository::{CodexCredentialRepository, CredentialRepositoryError};
use super::scheduling_projection::SchedulingProjectionCache;

pub use feedback::CodexAccountFailure;
pub use scheduling::{CodexCredentialLease, SelectCodexCredential};
pub(crate) use scheduling::{GenerationConstraints, SelectCodexProviderEndpointCredential};

const CYBER_POLICY_TIMEOUT: Duration = Duration::from_millis(100);
const MAX_ACCOUNT_SNAPSHOT_RETRIES: u32 = 3;

#[derive(Clone)]
pub(crate) struct CodexCyberPolicyScope {
    key: ProviderSessionAffinityKey,
    state: Option<ProviderSessionExclusions>,
}

pub struct CodexCredentialSelector {
    waiting: ConcurrencyWaitQueue<ProviderAccountId>,
    reserved_waiting: ConcurrencyWaitQueue<ProviderAccountId>,
    provider_kind: ProviderKind,
    repository: CodexCredentialRepository,
    leases: Arc<dyn ProviderLeasePort>,
    session_affinity: Arc<dyn ProviderSessionAffinityPort>,
    session_exclusions: Arc<dyn ProviderSessionExclusionPort>,
    quota: Arc<CodexCredentialQuotaService>,
    catalog: Arc<CodexCredentialCatalogService>,
    cooldowns: Arc<dyn ProviderCooldownPort>,
    upstream_info: Arc<dyn gateway_core::account::UpstreamInfoSource>,
    cookie_policy: CodexCookiePolicy,
    recovery_feedback: Mutex<RecoveryFeedback>,
    account_feedback: Arc<AccountFeedbackStats>,
    scheduling_projection: SchedulingProjectionCache,
    endpoint_protocols:
        Mutex<lru::LruCache<ProviderAccountId, (CredentialRevision, ApiKeyProtocol)>>,
}

impl CodexCredentialSelector {
    pub(crate) fn affinity_store(&self) -> (ProviderKind, Arc<dyn ProviderSessionAffinityPort>) {
        (self.provider_kind.clone(), self.session_affinity.clone())
    }

    #[must_use]
    // 选择器显式持有各能力边界，避免把 Provider 私有服务重新包装成通用容器
    #[expect(clippy::too_many_arguments)]
    pub fn new(
        provider_kind: ProviderKind,
        repository: CodexCredentialRepository,
        leases: Arc<dyn ProviderLeasePort>,
        session_affinity: Arc<dyn ProviderSessionAffinityPort>,
        session_exclusions: Arc<dyn ProviderSessionExclusionPort>,
        quota: Arc<CodexCredentialQuotaService>,
        catalog: Arc<CodexCredentialCatalogService>,
        cooldowns: Arc<dyn ProviderCooldownPort>,
        account_feedback: Arc<AccountFeedbackStats>,
        cookie_policy: CodexCookiePolicy,
        upstream_info: Arc<dyn gateway_core::account::UpstreamInfoSource>,
    ) -> Self {
        Self {
            waiting: leases.wait_queue(ProviderConcurrencyPool::Shared),
            reserved_waiting: leases.wait_queue(ProviderConcurrencyPool::Reserved),
            provider_kind,
            repository,
            leases,
            session_affinity,
            session_exclusions,
            quota,
            catalog,
            cooldowns,
            upstream_info,
            cookie_policy,
            recovery_feedback: Mutex::default(),
            account_feedback,
            scheduling_projection: SchedulingProjectionCache::default(),
            endpoint_protocols: Mutex::new(lru::LruCache::new(
                std::num::NonZeroUsize::new(8192).expect("positive capacity"),
            )),
        }
    }
}

impl fmt::Debug for CodexCredentialSelector {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CodexCredentialSelector")
            .field("repository", &"ProviderAccountStore")
            .field("leases", &"ProviderLeasePort")
            .field("quota", &"CodexCredentialQuotaService")
            .field("cookie_policy", &self.cookie_policy)
            .finish()
    }
}

#[derive(Debug, Error)]
pub enum CredentialSelectionError {
    #[error("request authorization revision could not be confirmed")]
    AdmissionUnavailable(#[source] gateway_core::error::ErrorSource),
    #[error("request was cancelled")]
    Cancelled,
    #[error("session account changed during native continuation")]
    ContinuationOwnerChanged,
    #[error("session account binding cannot be bypassed: {0}")]
    SessionBound(#[source] Box<CredentialSelectionError>),
    #[error(transparent)]
    QueueRejected(#[from] QueueRejection),
    #[error("{0} Timed out waiting for the session to switch accounts.")]
    IneligibleSessionAccountTimeout(&'static str),
    #[error("no eligible Codex account")]
    NoEligibleCredential,
    #[error(
        "no available WebSocket account; compatible account quota exhausted: {quota_exhausted}"
    )]
    WebSocketUnavailable { quota_exhausted: bool },
    #[error("upstream safety policy temporarily excludes accounts for this session")]
    SessionPolicyRestricted,
    #[error("the original session account is unavailable and migration is disabled")]
    SessionMigrationBlocked,
    #[error("all eligible Codex accounts have exhausted their quota")]
    QuotaExhausted { reset_at: Option<SystemTime> },
    #[error("Codex account capacity is unavailable")]
    CapacityUnavailable { retry_after: Option<Duration> },
    #[error("Codex account data is invalid")]
    InvalidCredential(#[source] Option<ErrorSource>),
    #[error("Codex account changed repeatedly during selection")]
    AccountSnapshotChanged,
    #[error("Codex credential revision conflict")]
    RevisionConflict(#[source] ErrorSource),
    #[error("Codex account store is unavailable")]
    Store(#[source] ErrorSource),
    #[error("Codex account lease runtime is unavailable")]
    Coordinator(#[source] ProviderStoreError),
    #[error("Codex Cookie policy rejected the value")]
    CookiePolicy(#[source] super::cookie::CookiePolicyError),
    #[error("account scheduling policy left no selectable account")]
    PolicyFiltered,
    #[error("account scheduling policy rejected the request")]
    PolicyRejected,
    #[error("account scheduling policy is unavailable")]
    PolicyUnavailable,
}

impl From<CredentialRepositoryError> for CredentialSelectionError {
    fn from(error: CredentialRepositoryError) -> Self {
        match &error {
            CredentialRepositoryError::InvalidCredentialData(_) => {
                Self::InvalidCredential(Some(ErrorSource::new(error)))
            }
            CredentialRepositoryError::RevisionConflict(_) => {
                Self::RevisionConflict(ErrorSource::new(error))
            }
            CredentialRepositoryError::Store(_) => Self::Store(ErrorSource::new(error)),
        }
    }
}

impl From<ProviderStoreError> for CredentialSelectionError {
    fn from(error: ProviderStoreError) -> Self {
        Self::Coordinator(error)
    }
}

impl From<super::cookie::CookiePolicyError> for CredentialSelectionError {
    fn from(error: super::cookie::CookiePolicyError) -> Self {
        Self::CookiePolicy(error)
    }
}
