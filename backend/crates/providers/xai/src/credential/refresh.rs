//! xAI OAuth refresh state machine；并发由 lease、写回由 credential revision CAS 保证

use std::collections::BTreeSet;
use std::fmt;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures::{StreamExt as _, stream};
use gateway_core::account::{
    AccountErrorReason, CredentialRevision, CredentialState, LoadedCredential, ProviderAccountId,
    ProviderRefreshQuery,
};
use gateway_core::lifecycle::CancellationToken;
use gateway_core::provider_ports::{
    ProviderCredentialStatePort, ProviderLeaseAcquisition, ProviderLeasePort, ProviderLeaseRequest,
    ProviderRefreshCapacityRequest, ProviderRefreshLeaseRequest, ProviderRefreshPolicy,
    ProviderRuntimePolicyPort, ProviderStoreError, provider_refresh_backoff_at,
    provider_refresh_retry_at,
};
use gateway_core::routing::ProviderKind;

use super::catalog::GrokCredentialCatalogService;
use super::repository::{
    GrokCredentialAdmin, GrokCredentialRepository, GrokCredentialRepositoryError, loaded_from_core,
};
use super::types::{
    GrokAccountProfile, GrokOAuthSecret, PreparedGrokCredentialRotation, RotateGrokCredential,
    RotateManagedGrokCredential, UpdateGrokCredentialState,
};
use crate::{
    DiscoveryDocument, FailureClass, GrokOAuthClient, OAuthError, RefreshTokenGrant,
    RefreshedTokenSet, SecretValue, TransportFailureKind,
};

const MAX_REFRESH_BATCH: u32 = 100;
const MAX_REFRESH_EXCLUSIONS: usize = 400;
const PROVIDER_NAME: &str = "xai";
const MAX_SECRET_BYTES: usize = 64 * 1_024;
const DISCOVERY_NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(5);
/// 连续失败计数窗口；静默满窗后计数过期归零
const REFRESH_BACKOFF_WINDOW: Duration = Duration::from_secs(30 * 60);
/// 窗口内先执行五次指数退避，再进入固定恢复周期
const REFRESH_BACKOFF_MAX_ATTEMPTS: u32 = 5;
/// 耗尽指数退避后的 OAuth 恢复周期
const REFRESH_RECOVERY_DELAY: Duration = Duration::from_secs(10 * 60);
/// 过期 AT 仍允许 RT 恢复的最长窗口
const REFRESH_RECOVERY_WINDOW: Duration = Duration::from_secs(24 * 60 * 60);

fn refresh_recovery_deadline(access_token_expires_at: Option<SystemTime>) -> Option<SystemTime> {
    access_token_expires_at.and_then(|expires_at| expires_at.checked_add(REFRESH_RECOVERY_WINDOW))
}

fn refresh_recovery_window_exhausted(
    access_token_expires_at: Option<SystemTime>,
    now: SystemTime,
) -> bool {
    refresh_recovery_deadline(access_token_expires_at).is_some_and(|deadline| deadline <= now)
}

fn bounded_refresh_retry_at(
    retry_at: SystemTime,
    access_token_expires_at: Option<SystemTime>,
    observed_at: SystemTime,
) -> SystemTime {
    let mut bounded = retry_at;
    if let Some(expires_at) = access_token_expires_at
        && expires_at > observed_at
        && bounded > expires_at
    {
        bounded = expires_at;
    }
    if let Some(deadline) = refresh_recovery_deadline(access_token_expires_at)
        && bounded > deadline
    {
        bounded = deadline;
    }
    bounded
}

/// 一个到期且已按 revision 读取明文 RT 的 xAI account
pub struct DueGrokCredential {
    account_id: ProviderAccountId,
    credential_revision: CredentialRevision,
    access_token_expires_at: Option<SystemTime>,
    refresh_token: SecretValue,
    id_token: Option<SecretValue>,
    scope: String,
    subject: String,
    email: Option<String>,
    upstream_account_id: Option<String>,
    plan_type: Option<String>,
    refresh_token_expires_at: Option<DateTime<Utc>>,
    outbound_proxy: Option<gateway_core::account::OutboundProxy>,
}

struct DueGrokRefreshBatch {
    credentials: Vec<DueGrokCredential>,
    failed_account_ids: Vec<ProviderAccountId>,
}

impl DueGrokCredential {
    #[must_use]
    pub const fn account_id(&self) -> &ProviderAccountId {
        &self.account_id
    }

    #[must_use]
    pub const fn credential_revision(&self) -> CredentialRevision {
        self.credential_revision
    }
}

impl fmt::Debug for DueGrokCredential {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DueGrokCredential")
            .field("account_id", &self.account_id)
            .field("credential_revision", &self.credential_revision)
            .field("access_token_expires_at", &self.access_token_expires_at)
            .field("refresh_token", &"[REDACTED]")
            .field("id_token", &self.id_token.as_ref().map(|_| "[REDACTED]"))
            .field("scope", &"[REDACTED]")
            .field("subject", &"[REDACTED]")
            .field("email", &self.email.as_ref().map(|_| "[REDACTED]"))
            .field("refresh_token_expires_at", &self.refresh_token_expires_at)
            .finish()
    }
}

#[derive(Clone)]
pub struct GrokRefreshTokens {
    pub access_token: SecretValue,
    pub rotated_refresh_token: Option<SecretValue>,
    pub expires_in: Duration,
}

impl fmt::Debug for GrokRefreshTokens {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GrokRefreshTokens")
            .field("access_token", &"[REDACTED]")
            .field(
                "rotated_refresh_token",
                &self.rotated_refresh_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("expires_in", &self.expires_in)
            .finish()
    }
}

#[derive(Debug, thiserror::Error, Clone, Copy, PartialEq, Eq)]
pub enum GrokRefreshFailure {
    #[error("xAI refresh token is invalid or expired")]
    InvalidGrant,
    #[error("xAI account is banned")]
    Banned,
    #[error("xAI refresh exchange has ambiguous send state")]
    Ambiguous,
    #[error("xAI refresh exchange failed before server processing")]
    Transient,
    #[error("xAI refresh response was rejected")]
    Rejected,
}

#[async_trait]
pub trait GrokCredentialRefresher: Send + Sync {
    async fn prepare_cycle(&self) -> Result<(), GrokRefreshFailure>;

    async fn refresh(
        &self,
        refresh_token: &SecretValue,
    ) -> Result<GrokRefreshTokens, GrokRefreshFailure>;
    async fn refresh_with_proxy(
        &self,
        token: &SecretValue,
        proxy: Option<&gateway_core::account::OutboundProxy>,
    ) -> Result<GrokRefreshTokens, GrokRefreshFailure> {
        if proxy.is_some() {
            return Err(GrokRefreshFailure::Transient);
        }
        self.refresh(token).await
    }
}

pub struct GrokOAuthRefreshClient {
    client: Arc<GrokOAuthClient>,
    discovery: tokio::sync::Mutex<CachedDiscovery>,
}

enum CachedDiscovery {
    Empty,
    Ready(Arc<DiscoveryDocument>),
    FailedUntil {
        retry_at: tokio::time::Instant,
        failure: GrokRefreshFailure,
    },
}

impl GrokOAuthRefreshClient {
    #[must_use]
    pub fn new(client: Arc<GrokOAuthClient>) -> Self {
        Self {
            client,
            discovery: tokio::sync::Mutex::new(CachedDiscovery::Empty),
        }
    }
}

#[async_trait]
impl GrokCredentialRefresher for GrokOAuthRefreshClient {
    async fn refresh_with_proxy(
        &self,
        token: &SecretValue,
        proxy: Option<&gateway_core::account::OutboundProxy>,
    ) -> Result<GrokRefreshTokens, GrokRefreshFailure> {
        if proxy.is_none() {
            return self.refresh(token).await;
        }
        let client = self.client.with_outbound_proxy(proxy.cloned());
        let discovery = client
            .discover()
            .await
            .map_err(classify_oauth_refresh_error)?;
        let tokens = client
            .refresh(&discovery, &RefreshTokenGrant::new(token.clone()))
            .await
            .map_err(classify_oauth_refresh_error)?;
        refreshed_tokens(tokens)
    }
    async fn prepare_cycle(&self) -> Result<(), GrokRefreshFailure> {
        let mut cached = self.discovery.lock().await;
        match &*cached {
            CachedDiscovery::Ready(_) => return Ok(()),
            CachedDiscovery::FailedUntil { retry_at, failure }
                if *retry_at > tokio::time::Instant::now() =>
            {
                return Err(*failure);
            }
            CachedDiscovery::Empty | CachedDiscovery::FailedUntil { .. } => {}
        }
        match self.client.discover().await {
            Ok(discovery) => {
                *cached = CachedDiscovery::Ready(Arc::new(discovery));
                Ok(())
            }
            Err(error) => {
                let failure = classify_oauth_refresh_error(error);
                *cached = CachedDiscovery::FailedUntil {
                    retry_at: tokio::time::Instant::now() + DISCOVERY_NEGATIVE_CACHE_TTL,
                    failure,
                };
                Err(failure)
            }
        }
    }

    async fn refresh(
        &self,
        refresh_token: &SecretValue,
    ) -> Result<GrokRefreshTokens, GrokRefreshFailure> {
        let discovery = match &*self.discovery.lock().await {
            CachedDiscovery::Ready(discovery) => discovery.clone(),
            CachedDiscovery::Empty | CachedDiscovery::FailedUntil { .. } => {
                return Err(GrokRefreshFailure::Rejected);
            }
        };
        let refreshed = self
            .client
            .refresh(
                discovery.as_ref(),
                &RefreshTokenGrant::new(refresh_token.clone()),
            )
            .await
            .map_err(classify_oauth_refresh_error)?;
        refreshed_tokens(refreshed)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GrokCredentialRefreshOutcome {
    Refreshed {
        account_id: ProviderAccountId,
        credential_revision: CredentialRevision,
    },
    Invalidated {
        account_id: ProviderAccountId,
    },
    Ambiguous {
        account_id: ProviderAccountId,
    },
    Transient {
        account_id: ProviderAccountId,
    },
    Rejected {
        account_id: ProviderAccountId,
    },
    LeaseUnavailable {
        account_id: ProviderAccountId,
    },
    Stale {
        account_id: ProviderAccountId,
    },
    Failed {
        account_id: ProviderAccountId,
    },
}

/// 一次 401 后的同账号 OAuth 恢复结论
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrokCredentialRecoveryOutcome {
    /// AT/RT 已由 CAS 刷新，或并发刷新已先完成
    Recovered,
    /// RT 或账号已被权威判定为不可恢复
    Rejected,
    /// 临时错误或 lease 竞争，本次不改变账号认证状态
    Unavailable,
}

#[async_trait]
pub trait GrokCredentialRecovery: Send + Sync {
    async fn recover_unauthorized(
        &self,
        account_id: &ProviderAccountId,
        credential_revision: CredentialRevision,
    ) -> GrokCredentialRecoveryOutcome;
}

#[derive(Debug, thiserror::Error)]
pub enum GrokCredentialRefreshError {
    #[error(transparent)]
    Repository(#[from] GrokCredentialRepositoryError),
    #[error(transparent)]
    Lease(#[from] ProviderStoreError),
    #[error("xAI credential refresh lease is busy")]
    LeaseBusy,
    #[error("xAI OAuth refresh response is invalid")]
    InvalidRefreshResponse,
    #[error("xAI OAuth refresh preparation failed")]
    Preparation,
    #[error("xAI OAuth manual refresh was rejected: {0}")]
    ManualFailure(GrokRefreshFailure),
}

pub struct GrokCredentialRefreshService {
    repository: GrokCredentialRepository,
    refresher: Arc<dyn GrokCredentialRefresher>,
    catalog: Arc<GrokCredentialCatalogService>,
    leases: Arc<dyn ProviderLeasePort>,
    credential_state: Arc<dyn ProviderCredentialStatePort>,
    runtime_policy: Arc<dyn ProviderRuntimePolicyPort>,
}

impl GrokCredentialRefreshService {
    pub fn new(
        repository: GrokCredentialRepository,
        refresher: Arc<dyn GrokCredentialRefresher>,
        catalog: Arc<GrokCredentialCatalogService>,
        leases: Arc<dyn ProviderLeasePort>,
        credential_state: Arc<dyn ProviderCredentialStatePort>,
        runtime_policy: Arc<dyn ProviderRuntimePolicyPort>,
    ) -> Self {
        Self {
            repository,
            refresher,
            catalog,
            leases,
            credential_state,
            runtime_policy,
        }
    }

    pub async fn refresh_due(
        &self,
    ) -> Result<Vec<GrokCredentialRefreshOutcome>, GrokCredentialRefreshError> {
        self.refresh_due_until(&CancellationToken::new()).await
    }

    pub async fn refresh_due_until(
        &self,
        cancellation: &CancellationToken,
    ) -> Result<Vec<GrokCredentialRefreshOutcome>, GrokCredentialRefreshError> {
        self.refresh_batch(&[], cancellation).await
    }

    async fn refresh_rejected(
        &self,
        account_id: &ProviderAccountId,
        credential_revision: CredentialRevision,
    ) -> Result<GrokCredentialRefreshOutcome, GrokCredentialRefreshError> {
        let loaded = match self.repository.load(account_id, credential_revision).await {
            Ok(loaded) => loaded,
            Err(error) if stale_repository_error(&error) => {
                return Ok(GrokCredentialRefreshOutcome::Stale {
                    account_id: account_id.clone(),
                });
            }
            Err(error) => return Err(error.into()),
        };
        if loaded.account.outbound_proxy().is_none() {
            self.refresher
                .prepare_cycle()
                .await
                .map_err(|_| GrokCredentialRefreshError::Preparation)?;
        }
        let policy = self.runtime_policy.load_refresh_policy().await?;
        let subject = loaded
            .account
            .upstream_user_id()
            .ok_or(GrokCredentialRepositoryError::InvalidCredentialData(None))?
            .to_owned();
        let credential = DueGrokCredential {
            account_id: account_id.clone(),
            credential_revision,
            access_token_expires_at: loaded.account.access_token_expires_at(),
            refresh_token: loaded.refresh_token,
            id_token: loaded.id_token,
            scope: loaded.scope,
            subject,
            email: loaded.account.email().map(str::to_owned),
            upstream_account_id: loaded.account.upstream_account_id().map(str::to_owned),
            plan_type: loaded.account.plan_type().map(str::to_owned),
            refresh_token_expires_at: loaded.refresh_token_expires_at,
            outbound_proxy: loaded.account.outbound_proxy().cloned(),
        };
        self.refresh_one_with_policy(credential, policy).await
    }

    /// 手工刷新一次原子读取的当前 credential；只返回 Provider 验证后的 CAS command，不写 Store
    pub async fn prepare_manual_refresh(
        &self,
        current: LoadedCredential,
    ) -> Result<PreparedGrokCredentialRotation, GrokCredentialRefreshError> {
        let account_id = current.account.id().clone();
        let expected_revision = current.account.revision();
        let loaded = super::repository::loaded_from_core(current.clone())?;
        let policy = self.runtime_policy.load_refresh_policy().await?;
        if loaded
            .refresh_token_expires_at
            .is_some_and(|expires_at| expires_at <= Utc::now())
        {
            return Err(GrokCredentialRefreshError::ManualFailure(
                GrokRefreshFailure::InvalidGrant,
            ));
        }
        if loaded.account.outbound_proxy().is_none() {
            self.refresher
                .prepare_cycle()
                .await
                .map_err(GrokCredentialRefreshError::ManualFailure)?;
        }
        let capacity_guard = match self
            .leases
            .try_acquire(ProviderLeaseRequest::RefreshCapacity(
                ProviderRefreshCapacityRequest::new(policy.concurrency()),
            ))
            .await?
        {
            ProviderLeaseAcquisition::Acquired(guard) => guard,
            ProviderLeaseAcquisition::Busy { .. } => {
                return Err(GrokCredentialRefreshError::LeaseBusy);
            }
        };
        let account_guard = match self
            .leases
            .try_acquire(ProviderLeaseRequest::Refresh(
                ProviderRefreshLeaseRequest::new(account_id.clone(), expected_revision),
            ))
            .await?
        {
            ProviderLeaseAcquisition::Acquired(guard) => guard,
            ProviderLeaseAcquisition::Busy { .. } => {
                return Err(GrokCredentialRefreshError::LeaseBusy);
            }
        };
        let tokens = self
            .refresher
            .refresh_with_proxy(&loaded.refresh_token, loaded.account.outbound_proxy())
            .await
            .map_err(GrokCredentialRefreshError::ManualFailure)?;
        if tokens.access_token.is_empty() || tokens.access_token.len() > MAX_SECRET_BYTES {
            return Err(GrokCredentialRefreshError::InvalidRefreshResponse);
        }
        let rotated_refresh_token = tokens.rotated_refresh_token.is_some();
        let refresh_token = tokens
            .rotated_refresh_token
            .unwrap_or_else(|| loaded.refresh_token.clone());
        if refresh_token.is_empty() || refresh_token.len() > MAX_SECRET_BYTES {
            return Err(GrokCredentialRefreshError::InvalidRefreshResponse);
        }
        let access_token_expires_at = refreshed_access_token_expiry(tokens.expires_in)
            .ok_or(GrokCredentialRefreshError::InvalidRefreshResponse)?;
        let subject = loaded
            .account
            .upstream_user_id()
            .ok_or(GrokCredentialRepositoryError::InvalidCredentialData(None))?
            .to_owned();
        let mut prepared = GrokCredentialAdmin
            .prepare_rotation(&RotateManagedGrokCredential {
                current,
                secret: GrokOAuthSecret {
                    access_token: tokens.access_token,
                    refresh_token,
                    id_token: loaded.id_token,
                    scope: loaded.scope,
                },
                verified_account: GrokAccountProfile {
                    subject,
                    email: loaded.account.email().map(str::to_owned),
                    upstream_account_id: loaded.account.upstream_account_id().map(str::to_owned),
                    plan_type: loaded.account.plan_type().map(str::to_owned),
                    access_token_expires_at,
                    refresh_token_expires_at: if rotated_refresh_token {
                        None
                    } else {
                        loaded.refresh_token_expires_at
                    },
                },
            })
            .map_err(GrokCredentialRefreshError::from)?;
        prepared.credential = prepared.credential.preserving_profile();
        Ok(prepared.with_refresh_guards(capacity_guard, account_guard))
    }

    pub async fn refresh_due_excluding(
        &self,
        excluded_account_ids: &[ProviderAccountId],
    ) -> Result<Vec<GrokCredentialRefreshOutcome>, GrokCredentialRefreshError> {
        self.refresh_batch(excluded_account_ids, &CancellationToken::new())
            .await
    }

    async fn refresh_batch(
        &self,
        excluded_account_ids: &[ProviderAccountId],
        cancellation: &CancellationToken,
    ) -> Result<Vec<GrokCredentialRefreshOutcome>, GrokCredentialRefreshError> {
        let load_candidates = async {
            let policy = self.runtime_policy.load_refresh_policy().await?;
            let batch = self
                .repository
                .list_due_refresh_batch_excluding(excluded_account_ids, policy)
                .await?;
            Ok::<_, GrokCredentialRefreshError>((policy, batch))
        };
        let Some(batch) = cancellation.run_until_cancelled(load_candidates).await else {
            return Ok(Vec::new());
        };
        let (policy, batch) = batch?;
        let mut outcomes = batch
            .failed_account_ids
            .into_iter()
            .map(|account_id| GrokCredentialRefreshOutcome::Failed { account_id })
            .collect::<Vec<_>>();
        let mut credentials = batch.credentials;
        if credentials.is_empty() {
            return Ok(outcomes);
        }
        if credentials
            .iter()
            .any(|credential| credential.outbound_proxy.is_none())
        {
            let Some(prepared) = cancellation
                .run_until_cancelled(self.refresher.prepare_cycle())
                .await
            else {
                return Ok(outcomes);
            };
            if prepared.is_err() {
                if credentials
                    .iter()
                    .all(|credential| credential.outbound_proxy.is_none())
                {
                    return Err(GrokCredentialRefreshError::Preparation);
                }
                // 默认出口发现失败不能阻止其他出口上的账号刷新
                credentials.retain(|credential| {
                    if credential.outbound_proxy.is_some() {
                        return true;
                    }
                    outcomes.push(GrokCredentialRefreshOutcome::Failed {
                        account_id: credential.account_id.clone(),
                    });
                    false
                });
            }
        }
        outcomes.reserve(credentials.len());
        // 停止领取新账号，已发出的令牌交换继续写回
        let candidates = credentials
            .into_iter()
            .take_while(|_| !cancellation.is_cancelled());
        let refreshed = stream::iter(candidates.map(|credential| async move {
            let account_id = credential.account_id.clone();
            (
                account_id,
                self.refresh_one_with_policy(credential, policy).await,
            )
        }))
        .buffer_unordered(policy.concurrency().get() as usize)
        .collect::<Vec<_>>()
        .await;
        for (account_id, result) in refreshed {
            match result {
                Ok(outcome) => outcomes.push(outcome),
                Err(error) => {
                    tracing::warn!(
                        account_id = %account_id,
                        error = %error,
                        "xAI OAuth refresh attempt failed"
                    );
                    outcomes.push(GrokCredentialRefreshOutcome::Failed { account_id });
                }
            }
        }
        Ok(outcomes)
    }

    async fn refresh_one_with_policy(
        &self,
        credential: DueGrokCredential,
        policy: ProviderRefreshPolicy,
    ) -> Result<GrokCredentialRefreshOutcome, GrokCredentialRefreshError> {
        let account_id = credential.account_id.clone();
        let observed_at = SystemTime::now();
        if credential
            .refresh_token_expires_at
            .is_some_and(|expires_at| expires_at <= DateTime::<Utc>::from(observed_at))
        {
            return self
                .persist_terminal_failure(
                    credential,
                    CredentialState::Expired,
                    AccountErrorReason::CredentialExpired,
                    "refresh_token_expired",
                )
                .await;
        }
        if refresh_recovery_window_exhausted(credential.access_token_expires_at, observed_at) {
            return self
                .persist_terminal_failure(
                    credential,
                    CredentialState::Expired,
                    AccountErrorReason::CredentialExpired,
                    "refresh_recovery_window_exhausted",
                )
                .await;
        }
        let capacity = self
            .leases
            .try_acquire(ProviderLeaseRequest::RefreshCapacity(
                ProviderRefreshCapacityRequest::new(policy.concurrency()),
            ))
            .await?;
        let _capacity_guard = match capacity {
            ProviderLeaseAcquisition::Acquired(guard) => guard,
            ProviderLeaseAcquisition::Busy { .. } => {
                return Ok(GrokCredentialRefreshOutcome::LeaseUnavailable { account_id });
            }
        };
        let lease = self
            .leases
            .try_acquire(ProviderLeaseRequest::Refresh(
                ProviderRefreshLeaseRequest::new(
                    account_id.clone(),
                    credential.credential_revision,
                ),
            ))
            .await?;
        let _guard = match lease {
            ProviderLeaseAcquisition::Acquired(guard) => guard,
            ProviderLeaseAcquisition::Busy { .. } => {
                return Ok(GrokCredentialRefreshOutcome::LeaseUnavailable { account_id });
            }
        };

        match self
            .refresher
            .refresh_with_proxy(
                &credential.refresh_token,
                credential.outbound_proxy.as_ref(),
            )
            .await
        {
            Ok(tokens) => self.persist_success(credential, tokens).await,
            Err(GrokRefreshFailure::InvalidGrant) => {
                self.persist_terminal_failure(
                    credential,
                    CredentialState::Expired,
                    AccountErrorReason::CredentialExpired,
                    "refresh_invalid_grant",
                )
                .await
            }
            Err(GrokRefreshFailure::Banned) => {
                self.persist_terminal_failure(
                    credential,
                    CredentialState::Banned,
                    AccountErrorReason::AccountBanned,
                    "account_banned",
                )
                .await
            }
            Err(GrokRefreshFailure::Ambiguous) => {
                if self
                    .persist_backoff(&credential, "refresh-ambiguous")
                    .await?
                {
                    Ok(GrokCredentialRefreshOutcome::Ambiguous { account_id })
                } else {
                    Ok(GrokCredentialRefreshOutcome::Stale { account_id })
                }
            }
            Err(GrokRefreshFailure::Transient) => {
                if self
                    .persist_backoff(&credential, "refresh-transient")
                    .await?
                {
                    Ok(GrokCredentialRefreshOutcome::Transient { account_id })
                } else {
                    Ok(GrokCredentialRefreshOutcome::Stale { account_id })
                }
            }
            Err(GrokRefreshFailure::Rejected) => {
                if self
                    .persist_backoff(&credential, "refresh-rejected")
                    .await?
                {
                    Ok(GrokCredentialRefreshOutcome::Rejected { account_id })
                } else {
                    Ok(GrokCredentialRefreshOutcome::Stale { account_id })
                }
            }
        }
    }

    async fn persist_success(
        &self,
        credential: DueGrokCredential,
        tokens: GrokRefreshTokens,
    ) -> Result<GrokCredentialRefreshOutcome, GrokCredentialRefreshError> {
        if tokens.access_token.is_empty() || tokens.access_token.len() > MAX_SECRET_BYTES {
            return Err(GrokCredentialRefreshError::InvalidRefreshResponse);
        }
        let rotated_refresh_token = tokens.rotated_refresh_token.is_some();
        let refresh_token = tokens
            .rotated_refresh_token
            .unwrap_or_else(|| credential.refresh_token.clone());
        if refresh_token.is_empty() || refresh_token.len() > MAX_SECRET_BYTES {
            return Err(GrokCredentialRefreshError::InvalidRefreshResponse);
        }
        let account_id = credential.account_id.clone();
        let access_expires_at = refreshed_access_token_expiry(tokens.expires_in)
            .ok_or(GrokCredentialRefreshError::InvalidRefreshResponse)?;
        let record = match self
            .repository
            .rotate_oauth_credential(&RotateGrokCredential {
                account_id: account_id.clone(),
                expected_revision: credential.credential_revision,
                secret: GrokOAuthSecret {
                    access_token: tokens.access_token,
                    refresh_token,
                    id_token: credential.id_token,
                    scope: credential.scope,
                },
                verified_account: GrokAccountProfile {
                    subject: credential.subject,
                    email: credential.email,
                    upstream_account_id: credential.upstream_account_id,
                    plan_type: credential.plan_type,
                    access_token_expires_at: access_expires_at,
                    refresh_token_expires_at: if rotated_refresh_token {
                        None
                    } else {
                        credential.refresh_token_expires_at
                    },
                },
            })
            .await
        {
            Ok(record) => record,
            Err(error) if stale_repository_error(&error) => {
                return Ok(GrokCredentialRefreshOutcome::Stale { account_id });
            }
            Err(error) => return Err(error.into()),
        };

        // 凭据提交后重新读取账号事实；刷新期间切换出口不会改变 credential CAS，
        // 但后续目录请求必须使用已提交的当前出口，不能复用旧的 token-only 请求
        let _ = self.catalog.refresh_account_catalog(&account_id).await;
        let _ = self
            .credential_state
            .clear_refresh_backoff(&account_id)
            .await;
        tracing::info!(
            account_id = %account_id,
            credential_revision = record.credential_revision.get(),
            access_token_expires_at = %access_expires_at,
            "xAI OAuth refresh succeeded"
        );
        Ok(GrokCredentialRefreshOutcome::Refreshed {
            account_id,
            credential_revision: record.credential_revision,
        })
    }

    async fn persist_terminal_failure(
        &self,
        credential: DueGrokCredential,
        credential_state: CredentialState,
        error_reason: AccountErrorReason,
        reason: &str,
    ) -> Result<GrokCredentialRefreshOutcome, GrokCredentialRefreshError> {
        let account_id = credential.account_id.clone();
        match self
            .repository
            .load(&account_id, credential.credential_revision)
            .await
        {
            Ok(_) => {}
            Err(error) if stale_repository_error(&error) => {
                return Ok(GrokCredentialRefreshOutcome::Stale { account_id });
            }
            Err(error) => return Err(error.into()),
        }
        match self
            .repository
            .update_state(&UpdateGrokCredentialState {
                account_id: account_id.clone(),
                expected_revision: credential.credential_revision,
                credential_state,
                error_reason: Some(error_reason),
                error_message: Some(reason.to_owned()),
                observed_at: Utc::now(),
            })
            .await
        {
            Ok(()) => {
                tracing::warn!(
                    account_id = %account_id,
                    ?credential_state,
                    reason,
                    access_token_expires_at = ?credential.access_token_expires_at
                        .map(DateTime::<Utc>::from),
                    recovery_deadline = ?refresh_recovery_deadline(credential.access_token_expires_at)
                        .map(DateTime::<Utc>::from),
                    "xAI OAuth refresh marked account terminal"
                );
                Ok(GrokCredentialRefreshOutcome::Invalidated { account_id })
            }
            Err(error) if stale_repository_error(&error) => {
                Ok(GrokCredentialRefreshOutcome::Stale { account_id })
            }
            Err(error) => Err(error.into()),
        }
    }

    async fn persist_backoff(
        &self,
        credential: &DueGrokCredential,
        reason: &'static str,
    ) -> Result<bool, GrokCredentialRefreshError> {
        let attempt = self
            .credential_state
            .record_refresh_backoff(&credential.account_id, REFRESH_BACKOFF_WINDOW)
            .await
            .unwrap_or(1);
        let observed_at = SystemTime::now();
        let retry_at = if attempt <= REFRESH_BACKOFF_MAX_ATTEMPTS {
            provider_refresh_backoff_at(&credential.account_id, observed_at, attempt, reason)?
        } else {
            provider_refresh_retry_at(
                &credential.account_id,
                observed_at,
                REFRESH_RECOVERY_DELAY,
                reason,
            )?
        };
        let retry_at =
            bounded_refresh_retry_at(retry_at, credential.access_token_expires_at, observed_at);
        match self
            .repository
            .defer_refresh(
                &credential.account_id,
                credential.credential_revision,
                retry_at,
            )
            .await
        {
            Ok(()) => {
                tracing::warn!(
                    account_id = %credential.account_id,
                    attempt,
                    reason,
                    retry_at = %DateTime::<Utc>::from(retry_at),
                    access_token_expires_at = ?credential.access_token_expires_at
                        .map(DateTime::<Utc>::from),
                    recovery_deadline = ?refresh_recovery_deadline(credential.access_token_expires_at)
                        .map(DateTime::<Utc>::from),
                    "xAI OAuth refresh deferred"
                );
                Ok(true)
            }
            Err(error) if stale_repository_error(&error) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }
}

#[async_trait]
impl GrokCredentialRecovery for GrokCredentialRefreshService {
    async fn recover_unauthorized(
        &self,
        account_id: &ProviderAccountId,
        credential_revision: CredentialRevision,
    ) -> GrokCredentialRecoveryOutcome {
        match self.refresh_rejected(account_id, credential_revision).await {
            Ok(
                GrokCredentialRefreshOutcome::Refreshed { .. }
                | GrokCredentialRefreshOutcome::Stale { .. },
            ) => GrokCredentialRecoveryOutcome::Recovered,
            Ok(GrokCredentialRefreshOutcome::Invalidated { .. }) => {
                GrokCredentialRecoveryOutcome::Rejected
            }
            Ok(GrokCredentialRefreshOutcome::Ambiguous { .. }) => {
                GrokCredentialRecoveryOutcome::Unavailable
            }
            Ok(
                GrokCredentialRefreshOutcome::Transient { .. }
                | GrokCredentialRefreshOutcome::Rejected { .. }
                | GrokCredentialRefreshOutcome::LeaseUnavailable { .. }
                | GrokCredentialRefreshOutcome::Failed { .. },
            )
            | Err(_) => GrokCredentialRecoveryOutcome::Unavailable,
        }
    }
}

impl GrokCredentialRepository {
    async fn list_due_refresh_batch_excluding(
        &self,
        excluded_account_ids: &[ProviderAccountId],
        policy: ProviderRefreshPolicy,
    ) -> Result<DueGrokRefreshBatch, GrokCredentialRepositoryError> {
        if excluded_account_ids.len() > MAX_REFRESH_EXCLUSIONS {
            return Err(GrokCredentialRepositoryError::InvalidInput(
                "refresh_exclusions",
            ));
        }
        let excluded = excluded_account_ids
            .iter()
            .cloned()
            .collect::<BTreeSet<_>>();
        let now = SystemTime::now();
        let provider = ProviderKind::new(PROVIDER_NAME).map_err(|source| {
            GrokCredentialRepositoryError::InvalidCredentialData(Some(
                gateway_core::error::ErrorSource::new(source),
            ))
        })?;
        let limit = NonZeroU32::new(MAX_REFRESH_BATCH)
            .ok_or(GrokCredentialRepositoryError::InvalidCredentialData(None))?;
        let query = ProviderRefreshQuery::new(
            provider,
            now.checked_add(policy.margin()).unwrap_or(now),
            now.checked_sub(REFRESH_RECOVERY_WINDOW)
                .unwrap_or(SystemTime::UNIX_EPOCH),
            now,
            excluded.into_iter().collect(),
            limit,
        );
        let candidates = self.list_refresh_candidates(query).await?;

        let mut due = Vec::with_capacity(candidates.len());
        let mut failed_account_ids = Vec::new();
        for candidate in candidates {
            let account_id = candidate.account.id().clone();
            let loaded = match loaded_from_core(candidate) {
                Ok(loaded) => loaded,
                Err(_) => {
                    failed_account_ids.push(account_id);
                    continue;
                }
            };
            let account = loaded.account;
            let Some(subject) = account.upstream_user_id() else {
                failed_account_ids.push(account.id().clone());
                continue;
            };
            due.push(DueGrokCredential {
                account_id: account.id().clone(),
                credential_revision: account.revision(),
                access_token_expires_at: account.access_token_expires_at(),
                refresh_token: loaded.refresh_token,
                id_token: loaded.id_token,
                scope: loaded.scope,
                subject: subject.to_owned(),
                email: account.email().map(str::to_owned),
                upstream_account_id: account.upstream_account_id().map(str::to_owned),
                plan_type: account.plan_type().map(str::to_owned),
                refresh_token_expires_at: loaded.refresh_token_expires_at,
                outbound_proxy: account.outbound_proxy().cloned(),
            });
        }
        Ok(DueGrokRefreshBatch {
            credentials: due,
            failed_account_ids,
        })
    }
}

fn refreshed_tokens(tokens: RefreshedTokenSet) -> Result<GrokRefreshTokens, GrokRefreshFailure> {
    let expires_in = tokens.expires_in().ok_or(GrokRefreshFailure::Rejected)?;
    Ok(GrokRefreshTokens {
        access_token: tokens.access_token().clone(),
        rotated_refresh_token: tokens.rotated_refresh_token().cloned(),
        expires_in,
    })
}

fn classify_oauth_refresh_error(error: OAuthError) -> GrokRefreshFailure {
    if let OAuthError::Transport { kind, .. } = &error {
        return match kind {
            TransportFailureKind::NotSent | TransportFailureKind::Tls => {
                GrokRefreshFailure::Transient
            }
            TransportFailureKind::Ambiguous | TransportFailureKind::Timeout => {
                GrokRefreshFailure::Ambiguous
            }
        };
    }
    match error.class() {
        FailureClass::CredentialPermanent => GrokRefreshFailure::InvalidGrant,
        FailureClass::Ambiguous => GrokRefreshFailure::Ambiguous,
        FailureClass::Transient
        | FailureClass::ConfigurationPermanent
        | FailureClass::UserActionRequired
        | FailureClass::Security
        | FailureClass::Unsupported => GrokRefreshFailure::Rejected,
    }
}

fn refreshed_access_token_expiry(expires_in: Duration) -> Option<DateTime<Utc>> {
    if expires_in.is_zero() {
        return None;
    }
    let expires = chrono::Duration::from_std(expires_in).ok()?;
    let observed_at = SystemTime::now();
    DateTime::<Utc>::from(observed_at).checked_add_signed(expires)
}

fn stale_repository_error(error: &GrokCredentialRepositoryError) -> bool {
    matches!(
        error,
        GrokCredentialRepositoryError::CredentialNotFound
            | GrokCredentialRepositoryError::Conflict(_)
            | GrokCredentialRepositoryError::StaleCredentialRevision(_)
    )
}
