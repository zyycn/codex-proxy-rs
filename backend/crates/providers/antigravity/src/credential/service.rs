//! 账号身份、凭据校验与带租约的授权轮换

use super::oauth::{GoogleOAuth, Material, VerifiedGrant, error};
use crate::transport::unsent;
use chrono::Utc;
use gateway_admin::{
    model::{
        Revision,
        provider_credentials::{
            AuthorizationMutationTarget, CredentialCommitGuard, PendingAuthorizationMutation,
            PreparedAuthorizationCredential, PreparedCredentialCreate, PreparedCredentialRotation,
            PreparedCredentialRotationFacts, ProviderDocument,
        },
    },
    ports::provider::{ProviderAdminError, ProviderAdminErrorKind as Kind},
};
use gateway_core::{
    account::{
        AccountErrorReason, AccountStateChange, CredentialRevision, CredentialState,
        LoadedCredential, OpaqueProviderData, OutboundProxy, ProviderAccount, ProviderAccountId,
        ProviderAccountStore,
    },
    error::{ProviderError, ProviderErrorKind, StoreErrorKind},
    provider_ports::{
        ProviderCredentialStatePort, ProviderLeaseAcquisition, ProviderLeaseGuard,
        ProviderLeasePort, ProviderLeaseRequest, ProviderRefreshCapacityRequest,
        ProviderRefreshLeaseRequest, ProviderRuntimePolicyPort,
    },
    routing::ProviderKind,
};
use serde_json::Value;
use std::{sync::Arc, time::SystemTime};
use uuid::Uuid;

pub(crate) enum Authentication {
    OAuth(Material),
    ApiKey(super::api_key::ApiKeyMaterial),
}

impl Authentication {
    pub(crate) fn is_direct_account_kind(kind: &str) -> bool {
        kind == "oauth"
    }

    pub(crate) fn token(&self) -> &str {
        match self {
            Self::OAuth(material) => &material.access_token,
            Self::ApiKey(material) => &material.api_key,
        }
    }
    pub(crate) fn into_token(self) -> String {
        match self {
            Self::OAuth(material) => material.access_token,
            Self::ApiKey(material) => material.api_key,
        }
    }
}

pub(crate) struct CredentialService {
    pub(crate) clients: Arc<crate::transport::ClientPool>,
    pub(super) refreshes:
        super::query::Queries<CredentialRevision, (ProviderAccountId, CredentialRevision)>,
    pub(super) kind: ProviderKind,
    pub(super) accounts: Arc<dyn ProviderAccountStore>,
    pub(super) leases: Arc<dyn ProviderLeasePort>,
    pub(super) runtime_policy: Arc<dyn ProviderRuntimePolicyPort>,
    pub(super) credential_state: Arc<dyn ProviderCredentialStatePort>,
    pub(super) oauth: Arc<GoogleOAuth>,
    pub(super) release: Arc<crate::profile::ReleaseService>,
}
impl CredentialService {
    pub(crate) fn new(
        kind: ProviderKind,
        ports: &gateway_core::provider_ports::ProviderStorePorts,
        oauth: Arc<GoogleOAuth>,
        release: Arc<crate::profile::ReleaseService>,
    ) -> Self {
        Self {
            clients: Default::default(),
            refreshes: Default::default(),
            kind,
            accounts: ports.accounts(),
            leases: ports.leases(),
            runtime_policy: ports.runtime_policy(),
            credential_state: ports.credential_state(),
            oauth,
            release,
        }
    }
    pub(crate) async fn background_refresh_enabled(&self) -> Result<bool, ProviderAdminError> {
        let settings = self
            .runtime_policy
            .load_provider_settings(&self.kind)
            .await
            .map_err(|e| error(Kind::Unavailable).with_source(e))?;
        settings
            .as_ref()
            .map_or(Ok(true), Self::parse_background_refresh)
    }

    pub(crate) fn parse_background_refresh(
        settings: &OpaqueProviderData,
    ) -> Result<bool, ProviderAdminError> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields, rename_all = "camelCase")]
        struct AccountQueries {
            #[serde(default = "scheduled")]
            background_refresh: bool,
        }
        const fn scheduled() -> bool {
            true
        }
        serde_json::from_value::<AccountQueries>(Value::Object(
            settings.expose_to_provider().clone(),
        ))
        .map(|value| value.background_refresh)
        .map_err(|e| {
            error(Kind::Invalid)
                .with_public_message("Antigravity 账号查询设置无效")
                .with_source(e)
        })
    }

    pub(super) async fn request_profile(
        &self,
    ) -> Result<crate::profile::ClientProfile, ProviderAdminError> {
        let configuration = self
            .runtime_policy
            .load_request_profile(&self.kind)
            .await
            .map_err(|e| error(Kind::Unavailable).with_source(e))?;
        match configuration {
            Some(configuration) => {
                let mut profile = crate::profile::resolve(&configuration, &self.release)?;
                // 后台操作没有入站请求，透传模式沿用平台默认客户端
                profile.passthrough = false;
                Ok(profile)
            }
            None => Ok(crate::profile::default_profile(&self.release)),
        }
    }
    pub(crate) fn material(&self, current: &LoadedCredential) -> Result<Material, ProviderError> {
        if current.account.authentication_kind() != "oauth" {
            return Err(unsent(ProviderErrorKind::InvalidRequest));
        }
        let material: Material = serde_json::from_value(serde_json::Value::Object(
            current.credential.expose_to_provider().clone(),
        ))
        .map_err(|_| unsent(ProviderErrorKind::ProviderInfrastructureUnavailable))?;
        if material.registration != self.oauth.registration()
            || current.account.upstream_user_id() != Some(material.subject.as_str())
            || current
                .account
                .access_token_expires_at()
                .is_some_and(|t| t <= SystemTime::now())
        {
            return Err(unsent(ProviderErrorKind::Unauthorized));
        }
        Ok(material)
    }

    pub(crate) fn authentication(
        &self,
        current: &LoadedCredential,
    ) -> Result<super::Authentication, ProviderError> {
        if current.account.authentication_kind() == super::api_key::API_KEY {
            return super::api_key::ApiKeyMaterial::load(current)
                .map(super::Authentication::ApiKey)
                .map_err(|_| unsent(ProviderErrorKind::ProviderInfrastructureUnavailable));
        }
        self.material(current).map(super::Authentication::OAuth)
    }
}
pub(super) struct RefreshGuards {
    _account: Box<dyn ProviderLeaseGuard>,
    _capacity: Box<dyn ProviderLeaseGuard>,
}

impl CredentialCommitGuard for RefreshGuards {
    fn finish(self: Box<Self>) {}
}

fn document(material: Material) -> Result<ProviderDocument, ProviderAdminError> {
    match serde_json::to_value(material) {
        Ok(Value::Object(map)) => Ok(ProviderDocument::new(OpaqueProviderData::new(map))),
        _ => Err(error(Kind::Internal)),
    }
}

impl CredentialService {
    pub(crate) async fn current(
        &self,
        id: &ProviderAccountId,
    ) -> Result<LoadedCredential, ProviderAdminError> {
        self.validate_current(self.accounts.load_current_credential(id).await)
    }

    pub(crate) async fn configuration_credential(
        &self,
        id: &ProviderAccountId,
    ) -> Result<LoadedCredential, ProviderAdminError> {
        self.validate_current(self.accounts.load_local_credential(id, None).await)
    }

    fn validate_current(
        &self,
        loaded: Result<LoadedCredential, gateway_core::error::StoreError>,
    ) -> Result<LoadedCredential, ProviderAdminError> {
        let loaded = loaded.map_err(|e| {
            error(match e.kind() {
                StoreErrorKind::InvalidData | StoreErrorKind::InvalidState => Kind::NotFound,
                StoreErrorKind::Unavailable => Kind::Unavailable,
                StoreErrorKind::Conflict => Kind::Conflict,
                _ => Kind::Internal,
            })
            .with_source(e)
        })?;
        if loaded.account.provider() != &self.kind
            || !matches!(loaded.account.authentication_kind(), "oauth" | "api_key")
        {
            return Err(error(Kind::NotFound));
        }
        Ok(loaded)
    }

    pub(super) async fn lock_rotation(
        &self,
        account: &ProviderAccount,
    ) -> Result<RefreshGuards, ProviderAdminError> {
        let policy = self
            .runtime_policy
            .load_refresh_policy()
            .await
            .map_err(|e| error(Kind::Unavailable).with_source(e))?;
        let leases = self.leases.clone();
        let acquire = |request| {
            let leases = leases.clone();
            async move {
                match leases
                    .try_acquire(request)
                    .await
                    .map_err(|e| error(Kind::Unavailable).with_source(e))?
                {
                    ProviderLeaseAcquisition::Acquired(guard) => Ok(guard),
                    ProviderLeaseAcquisition::Busy { .. } => Err(error(Kind::Conflict)),
                }
            }
        };
        let capacity = acquire(ProviderLeaseRequest::RefreshCapacity(
            ProviderRefreshCapacityRequest::new(policy.concurrency()),
        ))
        .await?;
        let guard = acquire(ProviderLeaseRequest::Refresh(
            ProviderRefreshLeaseRequest::new(account.id().clone(), account.revision()),
        ))
        .await?;
        // 排队期间禁用或切换代理不会推进凭据版本，取锁后重新核对出站资格与出口
        let latest = self.validate_current(
            self.accounts
                .load_credential(account.id(), account.revision())
                .await,
        )?;
        if latest.account.outbound_proxy() != account.outbound_proxy() {
            return Err(error(Kind::Conflict));
        }
        Ok(RefreshGuards {
            _account: guard,
            _capacity: capacity,
        })
    }

    pub(super) async fn prepare_grant(
        &self,
        pending: &PendingAuthorizationMutation,
        grant: VerifiedGrant,
    ) -> Result<PreparedAuthorizationCredential, ProviderAdminError> {
        match pending.target() {
            AuthorizationMutationTarget::Create { name } => {
                let account =
                    self.prepare_create(name.clone(), grant, pending.outbound_proxy().cloned())?;
                Ok(PreparedAuthorizationCredential::Create(Box::new(account)))
            }
            AuthorizationMutationTarget::Reauthorize { account_id } => {
                let loaded = self.current(account_id).await?;
                let guards = self.lock_rotation(&loaded.account).await?;
                Ok(PreparedAuthorizationCredential::Reauthorize(Box::new(
                    self.rotation(&loaded.account, grant, guards)?,
                )))
            }
        }
    }

    pub(super) fn prepare_create(
        &self,
        name: String,
        grant: VerifiedGrant,
        outbound_proxy: Option<OutboundProxy>,
    ) -> Result<PreparedCredentialCreate, ProviderAdminError> {
        let account_id = ProviderAccountId::new(format!("acct_{}", Uuid::now_v7().simple()))
            .map_err(|_| error(Kind::Internal))?;
        Ok(PreparedCredentialCreate {
            preserve_catalog_etag: Some(grant.material.registration.clone()),
            account_id,
            provider_kind: self.kind.clone(),
            name,
            email: grant.email,
            upstream_user_id: Some(grant.material.subject.clone()),
            upstream_account_id: None,
            plan_type: None,
            authentication_kind: "oauth".into(),
            provider_material: document(grant.material)?,
            has_refresh_token: true,
            access_token_expires_at: Some(grant.expires_at),
            next_refresh_at: None,
            enabled: true,
            credential_state: CredentialState::Ready,
            credential_observed_at: Utc::now(),
            model_access: None,
            outbound_proxy,
        })
    }

    pub(crate) async fn refresh_current(
        &self,
        current: &LoadedCredential,
    ) -> Result<PreparedCredentialRotation, ProviderAdminError> {
        if current.account.authentication_kind() != "oauth" {
            return Err(error(Kind::Unsupported));
        }
        let guards = self.lock_rotation(&current.account).await?;
        let previous: Material = serde_json::from_value(Value::Object(
            current.credential.expose_to_provider().clone(),
        ))
        .map_err(|_| error(Kind::Internal))?;
        if current.account.upstream_user_id() != Some(previous.subject.as_str()) {
            return Err(error(Kind::Conflict));
        }
        let profile = self.request_profile().await?;
        let grant = match self
            .oauth
            .refresh(&previous, current.account.outbound_proxy(), &profile)
            .await
        {
            Err(failure) if failure.kind() == Kind::CredentialRefreshRequired => {
                self.accounts
                    .apply_state_change(AccountStateChange {
                        account_id: current.account.id().clone(),
                        expected_revision: current.account.revision(),
                        credential_state: CredentialState::Invalid,
                        observed_at: std::time::SystemTime::now(),
                        error_reason: Some(AccountErrorReason::CredentialInvalid),
                        message: Some("凭据需要重新授权".into()),
                    })
                    .await
                    .map_err(|e| error(Kind::Unavailable).with_source(e))?;
                return Err(failure);
            }
            Err(failure) => {
                self.defer_refresh(current, previous.registration).await?;
                return Err(failure);
            }
            Ok(grant) => grant,
        };
        self.rotation(&current.account, grant, guards)
            .map(PreparedCredentialRotation::preserving_credential_state)
    }

    pub(super) fn rotation(
        &self,
        account: &ProviderAccount,
        grant: VerifiedGrant,
        guards: RefreshGuards,
    ) -> Result<PreparedCredentialRotation, ProviderAdminError> {
        if account.upstream_user_id() != Some(grant.material.subject.as_str()) {
            return Err(
                error(Kind::Conflict).with_public_message("授权的 Google 账号与原账号不一致")
            );
        }
        let facts = PreparedCredentialRotationFacts {
            account_id: account.id().clone(),
            provider_kind: self.kind.clone(),
            expected_credential_revision: Revision::new(account.revision().get())
                .map_err(|_| error(Kind::Internal))?,
            replacement_identity: None,
            name: account.name().to_owned(),
            email: grant.email,
            plan_type: None,
            preserve_profile: true,
            preserve_catalog_etag: Some(grant.material.registration.clone()),
            preserve_credential_state: false,
            preserve_access_token_expiry: false,
            provider_material: document(grant.material)?,
            has_refresh_token: true,
            access_token_expires_at: Some(grant.expires_at),
            next_refresh_at: None,
        };
        Ok(PreparedCredentialRotation::new(facts, Box::new(guards)))
    }
}
