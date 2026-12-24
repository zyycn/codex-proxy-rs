//! 登录设备的身份绑定、当前会话保护与可核对的登出编排

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
    time::SystemTime,
};

use chrono::Utc;
use gateway_admin::{
    model::account_devices::{AccountDevices, DeviceSignOut, DeviceSignOutResult},
    ports::provider::{ProviderAdminError, ProviderAdminErrorKind},
};
use gateway_core::{
    account::{ProviderAccount, ProviderAccountId},
    provider_ports::ProviderRuntimePolicyPort,
};
use secrecy::{ExposeSecret as _, SecretString};
use sha2::{Digest as _, Sha256};

use super::response::{ListedDevice, parse_devices, token_session};
use super::{DeviceProblem, problem};
use crate::credential::CodexCredentialRepository;
use crate::{
    profile::CodexWireProfileState,
    transport::{CodexBackendClient, CodexRequestContext, devices::DeviceRequest},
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
    account: ProviderAccount,
    authorization: SecretString,
    device_id: String,
    token_session: Option<String>,
    client: CodexBackendClient,
}

impl Identity {
    fn version(&self) -> String {
        // 绑定列表展示时的凭据版本，不向页面暴露 token 或上游身份
        hex::encode(Sha256::digest(format!(
            "{}:{}",
            self.account.id().as_str(),
            self.account.revision().get()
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
            .map_err(|_| admin_error(ProviderAdminErrorKind::Internal, "无法读取账号"))?
            .ok_or_else(|| admin_error(ProviderAdminErrorKind::NotFound, "账号不存在"))?;
        if account.provider().as_str() != "openai"
            || account.authentication_kind() != crate::credential::CODEX_AUTHENTICATION_KIND_OAUTH
        {
            return Err(admin_error(
                ProviderAdminErrorKind::Unsupported,
                "该账号不支持登录设备管理",
            ));
        }
        if account
            .access_token_expires_at()
            .is_some_and(|expiration| expiration <= SystemTime::now())
        {
            return Err(admin_error(
                ProviderAdminErrorKind::CredentialRefreshRequired,
                "账号凭据已过期，请刷新凭据或重新授权",
            ));
        }
        if account.upstream_account_id().is_none() {
            return Err(admin_error(
                ProviderAdminErrorKind::Invalid,
                "账号缺少上游身份，请重新授权",
            ));
        }
        let credential = self
            .repository
            .load_runtime_credential(&account)
            .await
            .map_err(|_| {
                admin_error(
                    ProviderAdminErrorKind::Conflict,
                    "账号凭据已变化，请重新打开登录设备",
                )
            })?;
        let authorization = credential
            .authentication
            .authorization_header()
            .map_err(|_| {
                admin_error(
                    ProviderAdminErrorKind::Invalid,
                    "账号凭据不可用，请重新授权",
                )
            })?;
        let profile = self
            .profile
            .resolve_global_request_profile(self.runtime_policy.as_ref())
            .await
            .map_err(|_| admin_error(ProviderAdminErrorKind::Unavailable, "无法读取请求设置"))?;
        let client = CodexBackendClient::new(
            self.http.clone(),
            self.base_url.clone(),
            self.profile.clone(),
        )
        .with_request_profile(profile)
        .for_account(&account)
        .map_err(|_| admin_error(ProviderAdminErrorKind::Unavailable, "账号出口不可用"))?;
        Ok(Identity {
            account,
            token_session: token_session(
                authorization
                    .expose_secret()
                    .strip_prefix("Bearer ")
                    .unwrap_or_default(),
            ),
            authorization,
            device_id: credential.installation_id,
            client,
        })
    }

    async fn ensure_current(&self, identity: &Identity) -> Result<(), DeviceProblem> {
        let current = self
            .repository
            .store()
            .get_account(identity.account.id())
            .await
            .map_err(|_| problem("account_unavailable", "无法核对账号，操作已停止"))?;
        if !current.is_some_and(|account| {
            account.provider() == identity.account.provider()
                && account.revision() == identity.account.revision()
                && account.upstream_account_id() == identity.account.upstream_account_id()
                && account.upstream_user_id() == identity.account.upstream_user_id()
        }) {
            return Err(problem(
                "account_changed",
                "账号凭据或身份已变化，请重新打开登录设备",
            ));
        }
        Ok(())
    }

    async fn request(
        &self,
        identity: &Identity,
        operation: DeviceRequest<'_>,
    ) -> Result<String, DeviceProblem> {
        self.ensure_current(identity).await?;
        let result = identity
            .client
            .device_request(
                CodexRequestContext::auxiliary(
                    identity.authorization.expose_secret(),
                    identity.account.upstream_account_id(),
                    "account_devices",
                    None,
                ),
                &identity.device_id,
                operation,
            )
            .await
            .map_err(|_| {
                problem(
                    "request_unconfirmed",
                    "设备请求未能确认，请刷新列表核对后再操作",
                )
            })?;
        if result.status.as_u16() == 401 {
            return Err(problem(
                "cpr_voided_early",
                "账号凭据已失效，操作已停止，请重新授权",
            ));
        }
        if !result.status.is_success() {
            return Err(problem(
                "upstream_rejected",
                "ChatGPT 未接受设备请求，操作已停止",
            ));
        }
        Ok(result.body)
    }

    async fn listed(&self, identity: &Identity) -> Result<Vec<ListedDevice>, DeviceProblem> {
        let body = self.request(identity, DeviceRequest::List).await?;
        self.ensure_current(identity).await?;
        parse_devices(
            &body,
            identity.account.id().as_str(),
            identity.token_session.as_deref(),
        )
    }

    pub(crate) async fn list(
        &self,
        id: &ProviderAccountId,
    ) -> Result<AccountDevices, ProviderAdminError> {
        let identity = self.identity(id).await?;
        let listed = self.listed(&identity).await.map_err(|error| {
            admin_error(
                if error.code == "cpr_voided_early" {
                    ProviderAdminErrorKind::CredentialRefreshRequired
                } else {
                    ProviderAdminErrorKind::BadGateway
                },
                error.message,
            )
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
            Err(problem(
                "account_changed",
                "账号凭据已变化，请重新打开登录设备",
            ))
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
                DeviceSignOut::All => {
                    self.request(&identity, DeviceRequest::All)
                        .await
                        .map(|_| DeviceSignOutResult {
                            all_requested: true,
                            ..Default::default()
                        })
                }
            }
        };
        Ok(outcome.unwrap_or_else(|problem| DeviceSignOutResult {
            problem: Some(problem),
            ..Default::default()
        }))
    }

    async fn revoke(&self, identity: &Identity, target: &str) -> Result<(), DeviceProblem> {
        let row = self
            .listed(identity)
            .await?
            .into_iter()
            .find(|row| row.view.id == target)
            .ok_or_else(|| problem("device_missing", "该设备已不在当前列表，请刷新后核对"))?;
        if !row.view.can_sign_out {
            return Err(problem(
                "current_protected",
                "当前设备不能单独登出，请使用登出全部设备",
            ));
        }
        self.request(identity, DeviceRequest::Revoke(&row.session))
            .await?;
        let after = self.listed(identity).await?;
        if after.iter().any(|device| device.view.id == row.view.id) {
            return Err(problem(
                "sign_out_unconfirmed",
                "尚未确认该设备登出，请稍后刷新列表核对",
            ));
        }
        Ok(())
    }
}

fn admin_error(kind: ProviderAdminErrorKind, message: &'static str) -> ProviderAdminError {
    ProviderAdminError::new(kind).with_public_message(message)
}
