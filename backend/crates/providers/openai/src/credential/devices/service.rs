//! 登录设备的身份绑定、当前会话保护与可核对的登出编排

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
    time::SystemTime,
};

use chrono::Utc;
use gateway_admin::model::problem::{AccountError, ProviderError};
use gateway_admin::{
    model::account_devices::{AccountDevices, DeviceSignOut, DeviceSignOutResult},
    ports::provider::{ProviderAdminError, ProviderAdminErrorKind},
};
use gateway_core::{account::ProviderAccountId, provider_ports::ProviderRuntimePolicyPort};
use secrecy::ExposeSecret as _;
use sha2::{Digest as _, Sha256};

use super::response::{ListedDevice, parse_devices, token_session};
use crate::credential::{
    CodexCredentialRepository, CredentialRepositoryError, account_request::AccountRequestIdentity,
};
use crate::{
    profile::CodexWireProfileState,
    transport::{CodexBackendClient, devices::DeviceRequest},
};

pub(crate) struct CodexCredentialDevicesService {
    repository: CodexCredentialRepository,
    profile: CodexWireProfileState,
    http: reqwest::Client,
    base_url: String,
    runtime_policy: Arc<dyn ProviderRuntimePolicyPort>,
    locks: Mutex<HashMap<ProviderAccountId, Weak<tokio::sync::Mutex<()>>>>,
}

struct Identity {
    request: AccountRequestIdentity,
    token_session: Option<String>,
    client: CodexBackendClient,
}

impl Identity {
    fn version(&self) -> String {
        // 绑定列表展示时的凭据版本，不向页面暴露 token 或上游身份
        hex::encode(Sha256::digest(format!(
            "{}:{}",
            self.request.account.id().as_str(),
            self.request.account.revision().get()
        )))
    }
}

impl CodexCredentialDevicesService {
    #[must_use]
    pub(crate) fn new(
        repository: CodexCredentialRepository,
        profile: CodexWireProfileState,
        http: reqwest::Client,
        base_url: String,
        runtime_policy: Arc<dyn ProviderRuntimePolicyPort>,
    ) -> Self {
        Self {
            repository,
            profile,
            http,
            base_url,
            runtime_policy,
            locks: Mutex::default(),
        }
    }

    async fn identity(&self, id: &ProviderAccountId) -> Result<Identity, ProviderAdminError> {
        let account = self
            .repository
            .store()
            .get_account(id)
            .await
            .map_err(|_| ProviderAdminError::new(ProviderAdminErrorKind::Internal))?
            .ok_or(AccountError::NotFound)?;
        if account.provider().as_str() != "openai"
            || account.authentication_kind() != crate::credential::CODEX_AUTHENTICATION_KIND_OAUTH
        {
            return Err(ProviderAdminError::new(ProviderAdminErrorKind::Unsupported)
                .with_problem(ProviderError::DeviceUnsupported));
        }
        if account
            .access_token_expires_at()
            .is_some_and(|expiration| expiration <= SystemTime::now())
        {
            return Err(
                ProviderAdminError::new(ProviderAdminErrorKind::CredentialRefreshRequired)
                    .with_problem(ProviderError::DeviceTokenExpired),
            );
        }
        let credential = self
            .repository
            .load_runtime_credential(&account)
            .await
            .map_err(|_| ProviderError::DeviceAccountChanged)?;
        let token_session = credential
            .authentication
            .oauth()
            .and_then(|secret| token_session(secret.access_token.expose_secret()));
        let request = AccountRequestIdentity::new(account, credential)
            .map_err(|_| ProviderError::DeviceCredentialInvalid)?;
        let profile = self
            .profile
            .resolve_global_request_profile(self.runtime_policy.as_ref())
            .await
            .map_err(|_| ProviderError::RequestSettingsUnavailable)?;
        let client = CodexBackendClient::new_with_policy(
            self.http.clone(),
            self.base_url.clone(),
            self.profile.clone(),
            self.repository.store().outbound_policy(),
        )
        .with_request_profile(profile);
        let client = request
            .client(&client)
            .map_err(|_| ProviderError::EgressUnavailable)?;
        Ok(Identity {
            request,
            token_session,
            client,
        })
    }

    async fn ensure_current(&self, identity: &Identity) -> Result<(), ProviderError> {
        let selected = &identity.request.account;
        let current = self
            .repository
            .store()
            .get_account(selected.id())
            .await
            .map_err(|_| ProviderError::DeviceAccountUnavailable)?;
        if !current.is_some_and(|account| {
            account.provider() == selected.provider()
                && account.revision() == selected.revision()
                && account.upstream_account_id() == selected.upstream_account_id()
                && account.upstream_user_id() == selected.upstream_user_id()
        }) {
            return Err(ProviderError::DeviceAccountChanged);
        }
        Ok(())
    }

    async fn request(
        &self,
        identity: &Identity,
        operation: DeviceRequest<'_>,
    ) -> Result<String, ProviderError> {
        self.ensure_current(identity).await?;
        let result = identity
            .client
            .device_request(identity.request.context("account_devices"), operation)
            .await
            .map_err(|_| ProviderError::DeviceRequestUnknown)?;
        if result.status.as_u16() == 401 {
            return Err(ProviderError::DeviceCredentialExpired);
        }
        if !result.status.is_success() {
            return Err(ProviderError::DeviceRequestRejected);
        }
        Ok(result.body)
    }

    async fn listed(&self, identity: &Identity) -> Result<Vec<ListedDevice>, ProviderError> {
        let body = self.request(identity, DeviceRequest::List).await?;
        self.ensure_current(identity).await?;
        parse_devices(
            &body,
            identity.request.account.id().as_str(),
            identity.token_session.as_deref(),
        )
    }

    pub(crate) async fn list(
        &self,
        id: &ProviderAccountId,
    ) -> Result<AccountDevices, ProviderAdminError> {
        let identity = self.identity(id).await?;
        let listed = self.listed(&identity).await.map_err(|problem| {
            let kind = if matches!(problem, ProviderError::DeviceCredentialExpired) {
                ProviderAdminErrorKind::CredentialRefreshRequired
            } else {
                ProviderAdminErrorKind::BadGateway
            };
            ProviderAdminError::new(kind).with_problem(problem)
        })?;
        Ok(AccountDevices {
            version: identity.version(),
            devices: listed.into_iter().map(|row| row.view).collect(),
            checked_at: Utc::now(),
        })
    }

    pub(crate) async fn sign_out(
        &self,
        id: &ProviderAccountId,
        version: &str,
        operation: DeviceSignOut,
    ) -> Result<DeviceSignOutResult, ProviderAdminError> {
        let lock = {
            let mut locks = self
                .locks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            locks.retain(|_, lock| lock.strong_count() > 0);
            match locks.get(id).and_then(Weak::upgrade) {
                Some(lock) => lock,
                None => {
                    let lock = Arc::new(tokio::sync::Mutex::new(()));
                    locks.insert(id.clone(), Arc::downgrade(&lock));
                    lock
                }
            }
        };
        let _guard = lock.lock().await;
        let identity = self.identity(id).await?;
        let outcome = if identity.version() != version {
            Err(ProviderError::DeviceAccountChanged)
        } else {
            match operation {
                DeviceSignOut::One(target) => {
                    self.revoke(&identity, &target)
                        .await
                        .map(|()| DeviceSignOutResult {
                            completed: 1,
                            ..Default::default()
                        })
                }
                DeviceSignOut::All => self.sign_out_all(&identity).await,
            }
        };
        Ok(outcome.unwrap_or_else(|problem| DeviceSignOutResult {
            problem: Some(problem),
            ..Default::default()
        }))
    }

    async fn sign_out_all(
        &self,
        identity: &Identity,
    ) -> Result<DeviceSignOutResult, ProviderError> {
        self.request(identity, DeviceRequest::All).await?;
        let problem = match self
            .repository
            .expire_signed_out_session(&identity.request.account)
            .await
        {
            Ok(()) => None,
            Err(CredentialRepositoryError::RevisionConflict(_)) => {
                Some(ProviderError::DeviceSignOutAccountChanged)
            }
            Err(_) => Some(ProviderError::DeviceSignOutUpdateFailed),
        };
        Ok(DeviceSignOutResult {
            all_requested: true,
            problem,
            ..Default::default()
        })
    }

    async fn revoke(&self, identity: &Identity, target: &str) -> Result<(), ProviderError> {
        let row = self
            .listed(identity)
            .await?
            .into_iter()
            .find(|row| row.view.id == target)
            .ok_or(ProviderError::DeviceMissing)?;
        if !row.view.can_sign_out {
            return Err(ProviderError::DeviceProtected);
        }
        self.request(identity, DeviceRequest::Revoke(&row.session))
            .await?;
        let after = self.listed(identity).await?;
        if after.iter().any(|device| device.view.id == row.view.id) {
            return Err(ProviderError::DeviceSignOutUnknown);
        }
        Ok(())
    }
}
