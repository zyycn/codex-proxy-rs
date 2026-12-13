//! Codex Authorization Code + PKCE/OIDC 管理流

use std::{fmt, sync::Arc, time::Duration};

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, TimeDelta, Utc};
use gateway_admin::model::{
    AdminError,
    provider_credentials::{
        AuthorizationCommitGuard, AuthorizationMutationTarget, AuthorizationOwner,
        PendingAuthorizationMutation,
    },
};
use gateway_core::account::{
    LoadedCredential, NewProviderAccount, ProviderAccountId, ProviderAccountStore,
};
use gateway_core::provider_ports::ProviderRuntimePolicyPort;
use secrecy::{ExposeSecret, SecretString};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq as _;
use url::Url;
use uuid::Uuid;

use super::admin::{
    CodexCredentialAdmin, CodexCredentialAdminError, OAuthAuthorization,
    PreparedCodexCredentialRotation, UnresolvedCodexOAuthCredential,
};
use super::codec::CodexCredentialCodec;
use super::recovery_log::{CodexOAuthRecoveryOperation, record_oauth_recovery};
use super::token_client::{
    AuthorizationCodeExchangeError, AuthorizationCodeExchanger, AuthorizationCodeGrant,
    AuthorizationTokenSet, OFFICIAL_CODEX_OAUTH_CLIENT_ID, OFFICIAL_CODEX_REDIRECT_URI,
};
use super::types::{parse_access_token_expiration, parse_chatgpt_jwt_claims};
use super::{CODEX_AUTHENTICATION_KIND_OAUTH, CodexCredentialData, SIWC, siwc};
use crate::profile::{CodexWireProfile, CodexWireProfileState};

const AUTHORIZATION_ENDPOINT: &str = "https://auth.openai.com/oauth/authorize";
const DESKTOP_AUTH_ENDPOINT: &str = "https://chatgpt.com/codex/desktop-auth";
const AUTHORIZATION_SCOPE: &str =
    "openid profile email offline_access api.connectors.read api.connectors.invoke";
const STREAMLINED_LOGIN_QUERY: &str = "codex_streamlined_login";
const NO_UNIVERSAL_LINKS_QUERY: &str = "no_universal_links";
const SURFACE_STABLE_ID_DOMAIN: &[u8] = b"openai/codex-desktop/surface-stable-id/v1\0";
const AUTHORIZATION_TTL: TimeDelta = TimeDelta::minutes(10);
const AUTHORIZATION_CLAIM_TTL: Duration = Duration::from_secs(90);
const MAX_CALLBACK_BYTES: usize = 16 * 1024;
const MAX_TEXT_BYTES: usize = 512;

#[derive(Clone, Debug)]
pub struct StartCodexOAuthAuthorization {
    pub mutation: PendingAuthorizationMutation,
}

#[derive(Clone, PartialEq, Eq)]
pub struct CodexOAuthAuthorizationStarted {
    pub flow_id: String,
    pub authorization_url: String,
    pub expires_at: DateTime<Utc>,
}

impl fmt::Debug for CodexOAuthAuthorizationStarted {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CodexOAuthAuthorizationStarted")
            .field("flow_id", &"<redacted>")
            .field("authorization_url", &"<redacted>")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

pub struct CompleteCodexOAuthAuthorization {
    pub owner_ref: String,
    pub flow_id: String,
    pub callback_url: SecretString,
}

/// OAuth exchange 后返回的 Provider prepared credential 及其原始事务信封
pub struct CompletedCodexOAuthAuthorization<T> {
    pub mutation: PendingAuthorizationMutation,
    pub credential: T,
    authorization_guard: Box<dyn AuthorizationCommitGuard>,
}

/// OAuth exchange 后唯一的 credential preparation 结果
pub enum CompletedCodexOAuthCredential {
    Create(Box<NewProviderAccount>),
    Reauthorize(Box<PreparedCodexCredentialRotation>),
}

impl fmt::Debug for CompletedCodexOAuthCredential {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Create(_) => formatter.write_str("Create([PREPARED])"),
            Self::Reauthorize(_) => formatter.write_str("Reauthorize([PREPARED])"),
        }
    }
}

impl<T> fmt::Debug for CompletedCodexOAuthAuthorization<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CompletedCodexOAuthAuthorization")
            .field("mutation", &self.mutation)
            .field("credential", &"[PREPARED]")
            .finish()
    }
}

impl<T> CompletedCodexOAuthAuthorization<T> {
    pub(crate) fn into_parts(
        self,
    ) -> (
        PendingAuthorizationMutation,
        T,
        Box<dyn AuthorizationCommitGuard>,
    ) {
        (self.mutation, self.credential, self.authorization_guard)
    }
}

impl fmt::Debug for CompleteCodexOAuthAuthorization {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CompleteCodexOAuthAuthorization")
            .field("owner_ref", &"<redacted>")
            .field("flow_id", &"<redacted>")
            .field("callback_url", &"<redacted>")
            .finish()
    }
}

pub struct CodexPendingAuthorization {
    flow_id: String,
    owner_ref: String,
    started_request_ref: String,
    name: String,
    expires_at: DateTime<Utc>,
    state: SecretString,
    nonce: SecretString,
    code_verifier: SecretString,
    installation_id: String,
    reauthorization: Option<ProviderAccountId>,
    mutation: PendingAuthorizationMutation,
}

pub struct StoredCodexPendingAuthorization {
    pub flow_id: String,
    pub owner_ref: String,
    pub started_request_ref: String,
    pub name: String,
    pub expires_at: DateTime<Utc>,
    pub state: SecretString,
    pub nonce: SecretString,
    pub code_verifier: SecretString,
    pub installation_id: String,
    pub reauthorization_account_id: Option<String>,
    pub mutation: PendingAuthorizationMutation,
}

impl CodexPendingAuthorization {
    pub fn from_stored(
        input: StoredCodexPendingAuthorization,
    ) -> Result<Self, CodexOAuthPendingStoreError> {
        let reauthorization = input
            .reauthorization_account_id
            .map(ProviderAccountId::new)
            .transpose()
            .map_err(|_| CodexOAuthPendingStoreError::InvalidValue)?;
        let pending = Self {
            flow_id: input.flow_id,
            owner_ref: input.owner_ref,
            started_request_ref: input.started_request_ref,
            name: input.name,
            expires_at: input.expires_at,
            state: input.state,
            nonce: input.nonce,
            code_verifier: input.code_verifier,
            installation_id: input.installation_id,
            reauthorization,
            mutation: input.mutation,
        };
        if !valid_text(&pending.flow_id)
            || !valid_text(&pending.owner_ref)
            || !valid_text(&pending.started_request_ref)
            || !(valid_text(&pending.name) || pending.name.is_empty())
            || pending.expires_at <= Utc::now()
            || !valid_secret(pending.state.expose_secret())
            || !valid_secret(pending.nonce.expose_secret())
            || !valid_secret(pending.code_verifier.expose_secret())
            || !valid_installation_id(&pending.installation_id)
            || !pending_mutation_matches(&pending)
        {
            return Err(CodexOAuthPendingStoreError::InvalidValue);
        }
        Ok(pending)
    }

    #[must_use]
    pub fn flow_id(&self) -> &str {
        &self.flow_id
    }

    #[must_use]
    pub fn owner_ref(&self) -> &str {
        &self.owner_ref
    }

    #[must_use]
    pub fn started_request_ref(&self) -> &str {
        &self.started_request_ref
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub const fn expires_at(&self) -> DateTime<Utc> {
        self.expires_at
    }

    #[must_use]
    pub const fn state(&self) -> &SecretString {
        &self.state
    }

    #[must_use]
    pub const fn nonce(&self) -> &SecretString {
        &self.nonce
    }

    #[must_use]
    pub const fn code_verifier(&self) -> &SecretString {
        &self.code_verifier
    }

    #[must_use]
    pub fn installation_id(&self) -> &str {
        &self.installation_id
    }

    #[must_use]
    pub const fn reauthorization(&self) -> Option<&ProviderAccountId> {
        self.reauthorization.as_ref()
    }

    #[must_use]
    pub const fn mutation(&self) -> &PendingAuthorizationMutation {
        &self.mutation
    }
}

impl fmt::Debug for CodexPendingAuthorization {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CodexPendingAuthorization")
            .field("flow_id", &"<redacted>")
            .field("owner_ref", &"<redacted>")
            .field("started_request_ref", &"<redacted>")
            .field("name", &self.name)
            .field("expires_at", &self.expires_at)
            .field("state", &"<redacted>")
            .field("nonce", &"<redacted>")
            .field("code_verifier", &"<redacted>")
            .field("installation_id", &"<pseudonymous>")
            .field("reauthorization", &self.reauthorization)
            .field("mutation", &self.mutation)
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CodexOAuthPendingStoreError {
    #[error("pending Codex OAuth flow is invalid")]
    InvalidValue,
    #[error("pending Codex OAuth flow already exists")]
    Conflict,
    #[error("pending Codex OAuth flow store is unavailable")]
    Unavailable,
}

#[async_trait]
pub trait CodexOAuthPendingStore: Send + Sync {
    async fn create(
        &self,
        pending: &CodexPendingAuthorization,
    ) -> Result<(), CodexOAuthPendingStoreError>;

    async fn claim(
        &self,
        owner_ref: &str,
        flow_id: &str,
        claim_ref: &str,
        claim_ttl: Duration,
    ) -> Result<CodexOAuthPendingClaimOutcome, CodexOAuthPendingStoreError>;

    async fn release_claim(
        &self,
        owner_ref: &str,
        flow_id: &str,
        claim_ref: &str,
    ) -> Result<bool, CodexOAuthPendingStoreError>;

    async fn consume_claim(
        &self,
        owner_ref: &str,
        flow_id: &str,
        claim_ref: &str,
    ) -> Result<bool, CodexOAuthPendingStoreError>;
}

pub enum CodexOAuthPendingClaimOutcome {
    Claimed(Box<CodexPendingAuthorization>),
    NotFound,
    InProgress,
}

#[derive(Debug, thiserror::Error)]
pub enum CodexOAuthAdminError {
    #[error("invalid Codex OAuth admin input")]
    InvalidInput,
    #[error("Codex OAuth flow was not found")]
    NotFound,
    #[error("Codex OAuth operation conflicts with current state")]
    Conflict,
    #[error("Codex OAuth flow expired")]
    FlowExpired,
    #[error("Codex OAuth callback was rejected")]
    CallbackRejected,
    #[error("ChatGPT token sharing was not granted")]
    SharingDisabled,
    #[error("Codex OAuth token exchange was rejected")]
    TokenRejected,
    #[error("Codex OAuth token exchange failed")]
    Exchange(#[source] AuthorizationCodeExchangeError),
    #[error("Codex OAuth pending storage is unavailable")]
    StorageUnavailable,
    #[error("Codex OAuth client profile is unavailable")]
    Profile(#[source] gateway_core::error::ErrorSource),
    #[error("Codex OAuth account mutation failed")]
    Credential,
}

impl From<siwc::Error> for CodexOAuthAdminError {
    fn from(error: siwc::Error) -> Self {
        match error {
            siwc::Error::Unavailable => Self::Exchange(AuthorizationCodeExchangeError::Unavailable),
            siwc::Error::Rejected => Self::TokenRejected,
            siwc::Error::SharingDisabled => Self::SharingDisabled,
            siwc::Error::Callback => Self::CallbackRejected,
        }
    }
}

#[async_trait]
pub trait CodexOAuthAdmin: Send + Sync {
    async fn start_authorization(
        &self,
        command: StartCodexOAuthAuthorization,
    ) -> Result<CodexOAuthAuthorizationStarted, CodexOAuthAdminError>;

    async fn complete_authorization(
        &self,
        command: CompleteCodexOAuthAuthorization,
    ) -> Result<CompletedCodexOAuthAuthorization<CompletedCodexOAuthCredential>, CodexOAuthAdminError>;
}

pub struct CodexOAuthAdminService {
    pending: Arc<dyn CodexOAuthPendingStore>,
    exchanger: Arc<dyn AuthorizationCodeExchanger>,
    store: Arc<dyn ProviderAccountStore>,
    credentials: CodexCredentialAdmin,
    oauth_client_id: String,
    siwc_host_id: Uuid,
    profile: CodexWireProfileState,
    runtime_policy: Arc<dyn ProviderRuntimePolicyPort>,
}

struct CodexOAuthAuthorizationCommitGuard {
    pending: Arc<dyn CodexOAuthPendingStore>,
    owner_ref: String,
    flow_id: String,
    claim_ref: String,
}

#[async_trait]
impl AuthorizationCommitGuard for CodexOAuthAuthorizationCommitGuard {
    async fn commit(self: Box<Self>) -> Result<(), AdminError> {
        let consumed = self
            .pending
            .consume_claim(&self.owner_ref, &self.flow_id, &self.claim_ref)
            .await
            .map_err(map_authorization_settlement_error)?;
        if consumed {
            Ok(())
        } else {
            Err(AdminError::conflict("授权状态已变更，请核对账号状态"))
        }
    }

    async fn abort(self: Box<Self>) -> Result<(), AdminError> {
        let released = self
            .pending
            .release_claim(&self.owner_ref, &self.flow_id, &self.claim_ref)
            .await
            .map_err(map_authorization_settlement_error)?;
        if released {
            Ok(())
        } else {
            Err(AdminError::unavailable(
                "授权流程未正常结束，请核对账号状态",
            ))
        }
    }
}

impl CodexOAuthAdminService {
    #[must_use]
    pub fn new(
        pending: Arc<dyn CodexOAuthPendingStore>,
        exchanger: Arc<dyn AuthorizationCodeExchanger>,
        store: Arc<dyn ProviderAccountStore>,
        credentials: CodexCredentialAdmin,
        profile: CodexWireProfileState,
        runtime_policy: Arc<dyn ProviderRuntimePolicyPort>,
    ) -> Self {
        Self {
            pending,
            exchanger,
            store,
            credentials,
            oauth_client_id: OFFICIAL_CODEX_OAUTH_CLIENT_ID.to_owned(),
            siwc_host_id: Uuid::new_v4(),
            profile,
            runtime_policy,
        }
    }

    #[must_use]
    pub fn with_siwc_host_id(mut self, host_id: Uuid) -> Self {
        self.siwc_host_id = host_id;
        self
    }

    #[must_use]
    pub fn with_oauth_client_id(mut self, oauth_client_id: impl Into<String>) -> Self {
        self.oauth_client_id = oauth_client_id.into();
        self
    }
}

#[async_trait]
impl CodexOAuthAdmin for CodexOAuthAdminService {
    async fn start_authorization(
        &self,
        command: StartCodexOAuthAuthorization,
    ) -> Result<CodexOAuthAuthorizationStarted, CodexOAuthAdminError> {
        let mut mutation = command.mutation;
        let mut registered = None;
        if !matches!(
            mutation.authentication_kind(),
            None | Some(SIWC | CODEX_AUTHENTICATION_KIND_OAUTH)
        ) {
            return Err(CodexOAuthAdminError::InvalidInput);
        }
        // 智能体名称仅用于首次动态注册，不能把本地账号备注作为名称发给上游
        let registering = mutation.authentication_kind() == Some(SIWC)
            && matches!(
                mutation.target(),
                AuthorizationMutationTarget::Create { .. }
            );
        if registering != mutation.agent_name().is_some()
            || mutation
                .agent_name()
                .is_some_and(|name| !valid_text(name) || name.trim().is_empty())
        {
            return Err(CodexOAuthAdminError::InvalidInput);
        }
        let (name, reauthorization, installation_id) = match mutation.target() {
            AuthorizationMutationTarget::Create { name } => {
                (name.clone(), None, Uuid::new_v4().to_string())
            }
            AuthorizationMutationTarget::Reauthorize { account_id } => {
                let current = self
                    .store
                    .load_current_credential(account_id)
                    .await
                    .map_err(map_store_error)?;
                if current.account.provider().as_str() != "openai"
                    || current.account.id() != account_id
                {
                    return Err(CodexOAuthAdminError::NotFound);
                }
                let (installation_id, client_id, _) = registration(&current)?;
                registered = client_id;
                if mutation
                    .authentication_kind()
                    .is_some_and(|kind| kind != current.account.authentication_kind())
                {
                    return Err(CodexOAuthAdminError::Conflict);
                }
                (
                    current.account.name().to_owned(),
                    Some(account_id.clone()),
                    installation_id,
                )
            }
        };
        if registered.is_some() {
            mutation = mutation.with_authentication_kind(Some(SIWC.to_owned()));
        }
        self.start_pending(mutation, name, reauthorization, installation_id, registered)
            .await
    }

    async fn complete_authorization(
        &self,
        command: CompleteCodexOAuthAuthorization,
    ) -> Result<CompletedCodexOAuthAuthorization<CompletedCodexOAuthCredential>, CodexOAuthAdminError>
    {
        if !valid_text(&command.owner_ref)
            || !valid_text(&command.flow_id)
            || command.callback_url.expose_secret().len() > MAX_CALLBACK_BYTES
        {
            return Err(CodexOAuthAdminError::InvalidInput);
        }
        let claim_ref = random_secret()?;
        let pending = self.claim_pending(&command, &claim_ref).await?;
        let completed = self
            .complete_claimed_authorization(pending, command.callback_url.expose_secret())
            .await;
        match completed {
            Ok((mutation, credential)) => Ok(CompletedCodexOAuthAuthorization {
                mutation,
                credential,
                authorization_guard: Box::new(CodexOAuthAuthorizationCommitGuard {
                    pending: Arc::clone(&self.pending),
                    owner_ref: command.owner_ref,
                    flow_id: command.flow_id,
                    claim_ref,
                }),
            }),
            Err(error) => {
                self.release_claim(&command, &claim_ref).await?;
                Err(error)
            }
        }
    }
}

impl CodexOAuthAdminService {
    async fn complete_claimed_authorization(
        &self,
        pending: CodexPendingAuthorization,
        callback_url: &str,
    ) -> Result<(PendingAuthorizationMutation, CompletedCodexOAuthCredential), CodexOAuthAdminError>
    {
        let mut transport = super::ResponsesTransport::oauth_default();
        let mut registered = None;
        let current = if let Some(target) = pending.reauthorization() {
            let current = self
                .store
                .load_current_credential(target)
                .await
                .map_err(map_store_error)?;
            let (installation_id, client_id, saved_transport) = registration(&current)?;
            registered = client_id;
            transport = saved_transport;
            if installation_id != pending.installation_id()
                || registered.is_some() != (pending.mutation.authentication_kind() == Some(SIWC))
            {
                return Err(CodexOAuthAdminError::Conflict);
            }
            Some(current)
        } else {
            None
        };
        let proxy = current
            .as_ref()
            .map_or(pending.mutation.outbound_proxy(), |current| {
                current.account.outbound_proxy()
            });
        let url = Url::parse(callback_url).map_err(|_| CodexOAuthAdminError::CallbackRejected)?;
        let (code, callback_state) = callback_parts(&url)?;
        if !constant_time_equal(
            pending.state.expose_secret().as_bytes(),
            callback_state.expose_secret().as_bytes(),
        ) {
            return Err(CodexOAuthAdminError::CallbackRejected);
        }
        if pending.mutation.authentication_kind() == Some(SIWC) {
            let client_id = siwc::callback_client_id(&url, registered.as_deref())?;
            let mut grant = siwc::exchange(
                pending.installation_id(),
                pending.nonce().expose_secret(),
                pending.code_verifier().expose_secret(),
                client_id,
                code.expose_secret(),
                proxy,
            )
            .await?;
            let credential = if let Some(current) = current {
                grant.data.transport = transport;
                CompletedCodexOAuthCredential::Reauthorize(Box::new(
                    grant.rotation(&current.account).map_err(map_admin_error)?,
                ))
            } else {
                let mut account = grant.create(pending.name).map_err(map_admin_error)?;
                account.account = account.account.with_outbound_proxy(proxy.cloned());
                CompletedCodexOAuthCredential::Create(Box::new(account))
            };
            return Ok((pending.mutation, credential));
        }
        let AuthorizationTokenSet {
            mut secret,
            id_token,
            scopes,
        } = self.exchange_pending(&pending, code, proxy).await?;
        let mutation = pending.mutation.clone();
        let access_token_expires_at =
            parse_access_token_expiration(secret.access_token.expose_secret());
        let metadata = parse_chatgpt_jwt_claims(id_token.expose_secret())
            .map_err(|_| CodexOAuthAdminError::TokenRejected)?
            .with_access_token_fallback(&secret.access_token);
        secret.id_token = Some(id_token);
        let credential = if let Some(current) = current {
            CompletedCodexOAuthCredential::Reauthorize(Box::new(
                self.credentials
                    .prepare_oauth_rotation(
                        current,
                        secret,
                        Some(OAuthAuthorization {
                            metadata,
                            client_id: self.oauth_client_id.clone(),
                            scopes,
                        }),
                        access_token_expires_at,
                        None,
                    )
                    .map_err(map_admin_error)?,
            ))
        } else {
            let account_id = format!("acct_{}", Uuid::now_v7().simple());
            let prepared = self
                .credentials
                .prepare_unresolved_oauth(UnresolvedCodexOAuthCredential {
                    account_id,
                    name: pending.name,
                    registration: super::codec::OAuthRegistration {
                        client_id: Some(self.oauth_client_id.clone()),
                        scopes,
                        ..super::codec::OAuthRegistration::new(pending.installation_id)
                    },
                    secret,
                    metadata,
                    access_token_expires_at,
                    next_refresh_at: None,
                    enabled: true,
                })
                .map_err(map_admin_error)?;
            CompletedCodexOAuthCredential::Create(Box::new(
                gateway_core::account::NewProviderAccount {
                    model_access: Default::default(),
                    account: prepared
                        .account
                        .with_outbound_proxy(mutation.outbound_proxy().cloned()),
                    credential: prepared.credential,
                },
            ))
        };
        Ok((mutation, credential))
    }
}

impl CodexOAuthAdminService {
    async fn start_pending(
        &self,
        mutation: PendingAuthorizationMutation,
        name: String,
        reauthorization: Option<ProviderAccountId>,
        installation_id: String,
        registered: Option<String>,
    ) -> Result<CodexOAuthAuthorizationStarted, CodexOAuthAdminError> {
        if !(valid_text(&name) || name.is_empty()) {
            return Err(CodexOAuthAdminError::InvalidInput);
        }
        let expires_at = Utc::now()
            .checked_add_signed(AUTHORIZATION_TTL)
            .ok_or(CodexOAuthAdminError::InvalidInput)?;
        let owner_ref = oauth_owner_ref(mutation.owner_binding().owner());
        let started_request_ref = mutation.owner_binding().started_request_id().to_owned();
        let pending = CodexPendingAuthorization::from_stored(StoredCodexPendingAuthorization {
            flow_id: random_secret()?,
            owner_ref,
            started_request_ref,
            name,
            expires_at,
            state: SecretString::from(random_secret()?),
            nonce: SecretString::from(random_secret()?),
            code_verifier: SecretString::from(random_secret()?),
            installation_id,
            reauthorization_account_id: reauthorization.as_ref().map(ToString::to_string),
            mutation,
        })
        .map_err(map_pending_error)?;
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(
            pending.code_verifier.expose_secret().as_bytes(),
        ));
        let authorization_url = if pending.mutation.authentication_kind() == Some(SIWC) {
            siwc::authorization_url(
                pending.state().expose_secret(),
                pending.nonce().expose_secret(),
                registered.as_deref(),
                pending.mutation.agent_name(),
                self.siwc_host_id,
                &challenge,
            )?
        } else {
            let profile = self
                .profile
                .resolve_global_request_profile(self.runtime_policy.as_ref())
                .await
                .map_err(CodexOAuthAdminError::Profile)?;
            authorization_url(&pending, &self.oauth_client_id, &profile, &challenge)?
        };
        self.pending
            .create(&pending)
            .await
            .map_err(map_pending_error)?;
        Ok(CodexOAuthAuthorizationStarted {
            flow_id: pending.flow_id.clone(),
            authorization_url,
            expires_at,
        })
    }

    async fn claim_pending(
        &self,
        command: &CompleteCodexOAuthAuthorization,
        claim_ref: &str,
    ) -> Result<CodexPendingAuthorization, CodexOAuthAdminError> {
        if !valid_text(&command.owner_ref)
            || !valid_text(&command.flow_id)
            || !valid_secret(claim_ref)
            || command.callback_url.expose_secret().len() > MAX_CALLBACK_BYTES
        {
            return Err(CodexOAuthAdminError::InvalidInput);
        }
        let pending = match self
            .pending
            .claim(
                &command.owner_ref,
                &command.flow_id,
                claim_ref,
                AUTHORIZATION_CLAIM_TTL,
            )
            .await
            .map_err(map_pending_error)?
        {
            CodexOAuthPendingClaimOutcome::Claimed(pending) => *pending,
            CodexOAuthPendingClaimOutcome::NotFound => return Err(CodexOAuthAdminError::NotFound),
            CodexOAuthPendingClaimOutcome::InProgress => {
                return Err(CodexOAuthAdminError::Conflict);
            }
        };
        if pending.expires_at <= Utc::now() {
            self.release_claim(command, claim_ref).await?;
            return Err(CodexOAuthAdminError::FlowExpired);
        }
        Ok(pending)
    }

    async fn release_claim(
        &self,
        command: &CompleteCodexOAuthAuthorization,
        claim_ref: &str,
    ) -> Result<(), CodexOAuthAdminError> {
        if self
            .pending
            .release_claim(&command.owner_ref, &command.flow_id, claim_ref)
            .await
            .map_err(map_pending_error)?
        {
            Ok(())
        } else {
            Err(CodexOAuthAdminError::StorageUnavailable)
        }
    }

    async fn exchange_pending(
        &self,
        pending: &CodexPendingAuthorization,
        code: SecretString,
        proxy: Option<&gateway_core::account::OutboundProxy>,
    ) -> Result<AuthorizationTokenSet, CodexOAuthAdminError> {
        let tokens = self
            .exchanger
            .exchange_with_proxy(
                AuthorizationCodeGrant {
                    code,
                    code_verifier: pending.code_verifier.clone(),
                },
                proxy,
            )
            .await
            .map_err(CodexOAuthAdminError::Exchange)?;
        let secret = &tokens.secret;
        record_oauth_recovery(
            CodexOAuthRecoveryOperation::AuthorizationCode,
            pending
                .reauthorization()
                .map(|account_id| account_id.as_str()),
            secret.access_token.expose_secret(),
            secret
                .refresh_token
                .as_ref()
                .map(ExposeSecret::expose_secret),
        );
        Ok(tokens)
    }
}

fn registration(
    current: &LoadedCredential,
) -> Result<(String, Option<String>, super::ResponsesTransport), CodexOAuthAdminError> {
    let data = CodexCredentialCodec::decode_complete(&current.credential)
        .map_err(|_| CodexOAuthAdminError::Credential)?;
    if data.authentication_kind() != current.account.authentication_kind() {
        return Err(CodexOAuthAdminError::Credential);
    }
    match data {
        CodexCredentialData::OAuth(data) => Ok((data.installation_id, None, data.transport)),
        CodexCredentialData::Siwc(data) => {
            Ok((data.installation_id, Some(data.client_id), data.transport))
        }
        CodexCredentialData::ApiKey(_) => Err(CodexOAuthAdminError::Credential),
    }
}

fn derive_surface_stable_id(installation_id: &str) -> Result<String, CodexOAuthAdminError> {
    let installation_id =
        Uuid::parse_str(installation_id).map_err(|_| CodexOAuthAdminError::Credential)?;
    let mut digest = Sha256::new();
    digest.update(SURFACE_STABLE_ID_DOMAIN);
    digest.update(installation_id.as_bytes());
    let digest = digest.finalize();
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(Uuid::from_bytes(bytes).hyphenated().to_string())
}

fn authorization_url(
    pending: &CodexPendingAuthorization,
    oauth_client_id: &str,
    profile: &CodexWireProfile,
    challenge: &str,
) -> Result<String, CodexOAuthAdminError> {
    let mut inner =
        Url::parse(AUTHORIZATION_ENDPOINT).map_err(|_| CodexOAuthAdminError::InvalidInput)?;
    let stable_id = derive_surface_stable_id(pending.installation_id())?;
    {
        let mut query = inner.query_pairs_mut();
        query
            .append_pair("response_type", "code")
            .append_pair("client_id", oauth_client_id)
            .append_pair("redirect_uri", OFFICIAL_CODEX_REDIRECT_URI)
            .append_pair("code_challenge", challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("state", pending.state.expose_secret())
            .append_pair("scope", AUTHORIZATION_SCOPE)
            .append_pair("id_token_add_organizations", "true")
            .append_pair("codex_cli_simplified_flow", "true")
            .append_pair("originator", &profile.originator);
        if !profile.desktop_version.is_empty() {
            query.append_pair("codex_app_version", &profile.desktop_version);
        }
        query
            .append_pair("source_surface_stable_id", &stable_id)
            .append_pair("codex_origin_stable_id", &stable_id)
            .append_pair(STREAMLINED_LOGIN_QUERY, "true");
    }

    let mut outer =
        Url::parse(DESKTOP_AUTH_ENDPOINT).map_err(|_| CodexOAuthAdminError::InvalidInput)?;
    outer
        .query_pairs_mut()
        .append_pair("authorize_url", inner.as_str())
        .append_pair(STREAMLINED_LOGIN_QUERY, "true")
        .append_pair(NO_UNIVERSAL_LINKS_QUERY, "1");
    Ok(outer.into())
}

fn callback_parts(url: &Url) -> Result<(SecretString, SecretString), CodexOAuthAdminError> {
    let mut code = None;
    let mut state = None;
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "code" => set_unique_callback_parameter(&mut code, value.into_owned())?,
            "state" => set_unique_callback_parameter(&mut state, value.into_owned())?,
            // 回调地址只承载 query 参数；安全绑定由唯一的 code/state、
            // 服务端保存的 state 和 PKCE token exchange 共同完成
            _ => {}
        }
    }
    let code = code.filter(|value| !value.is_empty());
    let state = state.filter(|value| !value.is_empty());
    match (code, state) {
        (Some(code), Some(state)) => Ok((SecretString::from(code), SecretString::from(state))),
        _ => Err(CodexOAuthAdminError::CallbackRejected),
    }
}

fn set_unique_callback_parameter(
    target: &mut Option<String>,
    value: String,
) -> Result<(), CodexOAuthAdminError> {
    if target.replace(value).is_some() {
        return Err(CodexOAuthAdminError::CallbackRejected);
    }
    Ok(())
}

fn random_secret() -> Result<String, CodexOAuthAdminError> {
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes).map_err(|_| CodexOAuthAdminError::StorageUnavailable)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn constant_time_equal(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len() && bool::from(left.ct_eq(right))
}

fn valid_text(value: &str) -> bool {
    !value.is_empty() && value.len() <= MAX_TEXT_BYTES && !value.chars().any(char::is_control)
}

fn valid_secret(value: &str) -> bool {
    valid_text(value) && value.len() >= 16
}

fn valid_installation_id(value: &str) -> bool {
    Uuid::parse_str(value)
        .ok()
        .is_some_and(|uuid| uuid.get_version_num() == 4)
}

pub(crate) fn oauth_owner_ref(owner: &AuthorizationOwner) -> String {
    let mut digest = Sha256::new();
    match owner {
        AuthorizationOwner::AdminSession { admin_user_id } => {
            digest.update(b"admin-session\0");
            digest.update(admin_user_id.as_bytes());
        }
        AuthorizationOwner::AdminApiKey => digest.update(b"admin-api-key"),
        AuthorizationOwner::System => digest.update(b"system"),
    }
    URL_SAFE_NO_PAD.encode(digest.finalize())
}

fn pending_mutation_matches(pending: &CodexPendingAuthorization) -> bool {
    if pending.mutation.provider_kind().as_str() != "openai"
        || pending.mutation.owner_binding().started_request_id() != pending.started_request_ref
        || oauth_owner_ref(pending.mutation.owner_binding().owner()) != pending.owner_ref
    {
        return false;
    }
    match (pending.mutation.target(), pending.reauthorization.as_ref()) {
        (AuthorizationMutationTarget::Create { name }, None) => name == &pending.name,
        (AuthorizationMutationTarget::Reauthorize { account_id }, Some(target)) => {
            account_id == target
        }
        _ => false,
    }
}

fn map_pending_error(error: CodexOAuthPendingStoreError) -> CodexOAuthAdminError {
    match error {
        CodexOAuthPendingStoreError::InvalidValue => CodexOAuthAdminError::InvalidInput,
        CodexOAuthPendingStoreError::Conflict => CodexOAuthAdminError::Conflict,
        CodexOAuthPendingStoreError::Unavailable => CodexOAuthAdminError::StorageUnavailable,
    }
}

fn map_authorization_settlement_error(error: CodexOAuthPendingStoreError) -> AdminError {
    match error {
        CodexOAuthPendingStoreError::InvalidValue => {
            AdminError::internal("OpenAI OAuth pending claim is invalid")
        }
        CodexOAuthPendingStoreError::Conflict => {
            AdminError::conflict("授权状态冲突，请核对账号状态")
        }
        CodexOAuthPendingStoreError::Unavailable => AdminError::unavailable("授权状态存储暂不可用"),
    }
}

fn map_admin_error(_: CodexCredentialAdminError) -> CodexOAuthAdminError {
    CodexOAuthAdminError::Credential
}

fn map_store_error(error: gateway_core::error::StoreError) -> CodexOAuthAdminError {
    match error.kind() {
        gateway_core::error::StoreErrorKind::Conflict => CodexOAuthAdminError::Conflict,
        gateway_core::error::StoreErrorKind::InvalidData
        | gateway_core::error::StoreErrorKind::InvalidState => CodexOAuthAdminError::NotFound,
        gateway_core::error::StoreErrorKind::Unavailable => {
            CodexOAuthAdminError::StorageUnavailable
        }
        _ => CodexOAuthAdminError::StorageUnavailable,
    }
}
