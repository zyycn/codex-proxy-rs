//! Codex Admin 输入的 Provider-owned 验证与明文 command preparation
//!
//! 本模块不读写 Store；应用层负责把已验证的 Core command 映射到
//! 持久层的原子配置 revision + audit 事务

use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;
use std::time::SystemTime;

use chrono::{DateTime, Utc};
use gateway_admin::model::credential_file::{CREDENTIAL_SCHEMA_VERSION, FileAccount};
use gateway_core::account::{
    AccountErrorReason, CredentialCasUpdate, CredentialRevision, CredentialState, LoadedCredential,
    NewProviderAccount, ProviderAccount, ProviderAccountId, ProviderAccountIdentity,
    ProviderAccountUpdate, QuotaState,
};
use gateway_core::provider_ports::{
    ProviderLeaseAcquisition, ProviderLeaseGuard, ProviderLeasePort, ProviderLeaseRequest,
    ProviderRefreshCapacityRequest, ProviderRefreshLeaseRequest, ProviderRuntimePolicyPort,
};
use gateway_core::routing::ProviderKind;
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;
use uuid::Uuid;

use super::ResponsesTransport;
use super::api_key::{ApiKeyCredentialData, ApiKeyProtocol, CODEX_AUTHENTICATION_KIND_API_KEY};
use super::codec::CodexCredentialCodec;
use super::recovery_log::{CodexOAuthRecoveryOperation, record_oauth_recovery};
use super::token_client::{
    OpenAiTokenClient, PersonalAccessTokenError, RefreshFailure, TokenRefresher,
};
use super::types::{
    CODEX_AUTHENTICATION_KIND_OAUTH, CodexAccountProfile, CodexCredentialData, CodexOAuthMetadata,
    CodexOAuthSecret, parse_access_token_expiration, parse_chatgpt_jwt_claims,
};

const PROVIDER_NAME: &str = "openai";
const MAX_BATCH: usize = 200;
const MAX_IMPORT_DOCUMENT_BYTES: usize = 64 * 1024 * 1024;

pub struct ImportCodexOAuthCredential {
    pub account_id: String,
    pub name: String,
    pub secret: CodexOAuthSecret,
    pub verified_account: CodexAccountProfile,
    pub next_refresh_at: Option<DateTime<Utc>>,
    pub enabled: bool,
}

/// OAuth credential 的最小创建输入
///
/// OAuth metadata 来自 ID token/access token 的本地 payload 解析；PAT metadata
/// 来自 auth whoami 验证
/// 两者均不从导入文档信任身份字段
pub(crate) struct UnresolvedCodexOAuthCredential {
    pub(crate) account_id: String,
    pub(crate) name: String,
    pub(super) registration: super::codec::OAuthRegistration,
    pub(crate) secret: CodexOAuthSecret,
    pub(crate) metadata: CodexOAuthMetadata,
    pub(crate) access_token_expires_at: Option<DateTime<Utc>>,
    pub(crate) next_refresh_at: Option<DateTime<Utc>>,
    pub(crate) enabled: bool,
}

pub(crate) struct OAuthAuthorization {
    pub metadata: CodexOAuthMetadata,
    pub client_id: String,
    pub scopes: Option<Vec<String>>,
}

impl fmt::Debug for UnresolvedCodexOAuthCredential {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("UnresolvedCodexOAuthCredential")
            .field("account_id", &self.account_id)
            .field("name", &self.name)
            .field("installation_id", &"<pseudonymous>")
            .field("secret", &"<redacted>")
            .field("metadata", &self.metadata)
            .field("access_token_expires_at", &self.access_token_expires_at)
            .field("next_refresh_at", &self.next_refresh_at)
            .field("enabled", &self.enabled)
            .finish()
    }
}

impl std::fmt::Debug for ImportCodexOAuthCredential {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ImportCodexOAuthCredential")
            .field("account_id", &self.account_id)
            .field("name", &self.name)
            .field("secret", &"<redacted>")
            .field("verified_account", &self.verified_account)
            .field("next_refresh_at", &self.next_refresh_at)
            .field("enabled", &self.enabled)
            .finish()
    }
}

/// Provider-owned 文档归一后的唯一 Core 写入批次
pub struct PreparedCodexAccountImport {
    accounts: Vec<NewProviderAccount>,
}

impl PreparedCodexAccountImport {
    #[must_use]
    pub fn accounts(&self) -> &[NewProviderAccount] {
        &self.accounts
    }

    #[must_use]
    pub fn into_accounts(self) -> Vec<NewProviderAccount> {
        self.accounts
    }
}

impl fmt::Debug for PreparedCodexAccountImport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PreparedCodexAccountImport")
            .field("account_count", &self.accounts.len())
            .field("accounts", &"<redacted>")
            .finish()
    }
}

struct ParsedCodexImportAccount {
    model_access: Option<gateway_core::account::AccountModelAccess>,
    name: Option<String>,
    email: Option<String>,
    authentication: ParsedCodexAuthentication,
    outbound_proxy: Option<gateway_core::account::OutboundProxy>,
}

#[derive(Debug)]
enum ParsedCodexAuthentication {
    OAuth(ParsedOAuthAuthentication),
    Siwc(CodexCprSiwcAuthorization),
    ApiKey(ApiKeyCredentialData),
}

struct ParsedOAuthAuthentication {
    registration: Option<super::codec::OAuthRegistration>,
    access_token_expires_at: Option<DateTime<Utc>>,
    next_refresh_at: Option<DateTime<Utc>>,
    access_token: Option<String>,
    refresh_token: Option<String>,
    id_token: Option<String>,
}

impl fmt::Debug for ParsedOAuthAuthentication {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OAuth")
            .field(
                "access_token",
                &self.access_token.as_ref().map(|_| "<redacted>"),
            )
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "<redacted>"),
            )
            .field("id_token", &self.id_token.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

impl fmt::Debug for ParsedCodexImportAccount {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ParsedCodexImportAccount")
            .field("name", &self.name)
            .field("email", &self.email.as_ref().map(|_| "<redacted>"))
            .field("authentication", &self.authentication)
            .finish()
    }
}

/// CPR canonical 账号导出文档；只允许显式序列化，Debug 永不输出 credential secret
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexCprExportDocument {
    accounts: Vec<FileAccount>,
}

impl CodexCprExportDocument {
    #[must_use]
    pub fn len(&self) -> usize {
        self.accounts.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.accounts.is_empty()
    }

    pub fn into_json(self) -> Result<Value, CodexCredentialAdminError> {
        serde_json::to_value(self).map_err(|_| CodexCredentialAdminError::InvalidCredential)
    }
}

impl fmt::Debug for CodexCprExportDocument {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CodexCprExportDocument")
            .field("account_count", &self.accounts.len())
            .field("accounts", &"<redacted>")
            .finish()
    }
}

// SIWC 的令牌与签发它的动态注册必须一同迁移，不能按普通 OAuth 令牌重新交换
struct CodexCprSiwcAuthorization {
    credentials: super::SiwcCredential,
    access_token_expires_at: DateTime<Utc>,
    next_refresh_at: Option<DateTime<Utc>>,
}

impl fmt::Debug for CodexCprSiwcAuthorization {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Siwc([REDACTED])")
    }
}

/// Provider 验证后的 rotation；App 只做 Core -> Store command 的机械映射
pub struct PreparedCodexCredentialRotation {
    pub profile: ProviderAccountUpdate,
    pub credential: CredentialCasUpdate,
    pub replacement_identity: Option<ProviderAccountIdentity>,
    refresh_guards: Option<ProviderRefreshGuards>,
}

pub(crate) struct ProviderRefreshGuards {
    _capacity: Box<dyn ProviderLeaseGuard>,
    _account: Box<dyn ProviderLeaseGuard>,
}

impl std::fmt::Debug for PreparedCodexCredentialRotation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PreparedCodexCredentialRotation")
            .field("profile", &self.profile)
            .field("credential", &self.credential)
            .field("replacement_identity", &self.replacement_identity)
            .field(
                "refresh_guards",
                &self.refresh_guards.as_ref().map(|_| "<held>"),
            )
            .finish()
    }
}

impl PreparedCodexCredentialRotation {
    /// 将 command 与 lease 一起交给 App；App 必须让返回的 guard 活到 CAS 提交结束
    #[must_use]
    pub fn into_parts(
        self,
    ) -> (
        ProviderAccountUpdate,
        CredentialCasUpdate,
        Option<ProviderAccountIdentity>,
        PreparedCodexCredentialRotationGuard,
    ) {
        (
            self.profile,
            self.credential,
            self.replacement_identity,
            PreparedCodexCredentialRotationGuard(self.refresh_guards),
        )
    }
}

/// 手工刷新从 token exchange 到数据库 CAS 完成期间持有的 Redis lease
pub struct PreparedCodexCredentialRotationGuard(Option<ProviderRefreshGuards>);

impl fmt::Debug for PreparedCodexCredentialRotationGuard {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("PreparedCodexCredentialRotationGuard")
            .field(&self.0.as_ref().map(|_| "<held>"))
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CodexCredentialAdminError {
    #[error(transparent)]
    PersonalAccessToken(#[from] PersonalAccessTokenError),
    #[error("Codex account input is invalid")]
    InvalidInput,
    #[error("Codex credential JSON is invalid")]
    InvalidCredential,
    #[error("Codex account was not found")]
    NotFound,
    #[error("Codex account has no refresh token")]
    MissingRefreshToken,
    #[error("Codex refresh lease is unavailable")]
    RefreshLeaseUnavailable,
    #[error("Codex refresh token was rejected")]
    RefreshRejected {
        code: Option<String>,
        message: Option<String>,
    },
    #[error("Codex account is banned")]
    AccountBanned { message: Option<String> },
    #[error("Codex refresh service is unavailable")]
    RefreshUnavailable,
    #[error("Codex refresh upstream returned HTTP {status}")]
    RefreshUpstream {
        status: u16,
        code: Option<String>,
        message: Option<String>,
    },
    #[error("Codex refresh send state is ambiguous")]
    RefreshAmbiguous { message: Option<String> },
}

impl CodexCredentialAdminError {
    #[must_use]
    pub fn upstream_message(&self) -> Option<&str> {
        match self {
            Self::RefreshRejected { message, .. }
            | Self::AccountBanned { message }
            | Self::RefreshUpstream { message, .. }
            | Self::RefreshAmbiguous { message } => message.as_deref(),
            Self::PersonalAccessToken(_)
            | Self::InvalidInput
            | Self::InvalidCredential
            | Self::NotFound
            | Self::MissingRefreshToken
            | Self::RefreshLeaseUnavailable
            | Self::RefreshUnavailable => None,
        }
    }
}

impl super::siwc::Grant {
    pub(super) fn create(
        self,
        name: String,
    ) -> Result<NewProviderAccount, CodexCredentialAdminError> {
        let account = ProviderAccount::new(
            ProviderAccountId::new(format!("acct_{}", Uuid::now_v7().simple()))
                .map_err(|_| CodexCredentialAdminError::InvalidInput)?,
            ProviderKind::new(PROVIDER_NAME)
                .map_err(|_| CodexCredentialAdminError::InvalidInput)?,
            name,
            Some(self.data.subject.clone()),
            super::SIWC.to_owned(),
            CredentialRevision::new(1).map_err(|_| CodexCredentialAdminError::InvalidCredential)?,
            Some(self.expires_at),
        )
        .with_profile(self.email, None, None)
        .with_account_facts(
            true,
            CredentialState::Ready,
            QuotaState::unknown(),
            None,
            None,
        )
        .with_refresh_schedule(true, self.next_refresh_at);
        let credential =
            CodexCredentialCodec::encode_complete(CodexCredentialData::Siwc(self.data))
                .map_err(|_| CodexCredentialAdminError::InvalidCredential)?;
        Ok(NewProviderAccount {
            account,
            credential,
            model_access: None,
        })
    }

    pub(super) fn rotation(
        self,
        account: &ProviderAccount,
    ) -> Result<PreparedCodexCredentialRotation, CodexCredentialAdminError> {
        if account.authentication_kind() != super::SIWC
            || account.upstream_user_id() != Some(self.data.subject.as_str())
        {
            return Err(CodexCredentialAdminError::InvalidCredential);
        }
        let profile = super::repository::unchanged_profile(account);
        let credential =
            CodexCredentialCodec::encode_complete(CodexCredentialData::Siwc(self.data))
                .map_err(|_| CodexCredentialAdminError::InvalidCredential)?;
        let credential = CredentialCasUpdate::new(
            account.id().clone(),
            account.revision(),
            profile.clone(),
            credential,
            true,
            Some(self.expires_at),
            self.next_refresh_at,
        )
        .map_err(|_| CodexCredentialAdminError::InvalidCredential)?
        .preserving_profile();
        Ok(PreparedCodexCredentialRotation {
            profile,
            credential,
            replacement_identity: None,
            refresh_guards: None,
        })
    }
}

/// 无状态的 Codex Admin command preparer
#[derive(Debug, Default, Clone, Copy)]
pub struct CodexCredentialAdmin;

impl CodexCredentialAdmin {
    fn prepare_api_key(
        &self,
        account_id: String,
        name: String,
        data: ApiKeyCredentialData,
    ) -> Result<NewProviderAccount, CodexCredentialAdminError> {
        if name.trim().is_empty() {
            return Err(CodexCredentialAdminError::InvalidInput);
        }
        let credential = CodexCredentialCodec::encode_complete(CodexCredentialData::ApiKey(data))
            .map_err(|_| CodexCredentialAdminError::InvalidCredential)?;
        let account = ProviderAccount::new(
            ProviderAccountId::new(account_id)
                .map_err(|_| CodexCredentialAdminError::InvalidInput)?,
            ProviderKind::new(PROVIDER_NAME)
                .map_err(|_| CodexCredentialAdminError::InvalidInput)?,
            name,
            None,
            CODEX_AUTHENTICATION_KIND_API_KEY.to_owned(),
            CredentialRevision::new(1).map_err(|_| CodexCredentialAdminError::InvalidCredential)?,
            None,
        )
        .with_account_facts(
            true,
            CredentialState::Ready,
            QuotaState::unknown(),
            None,
            None,
        );
        Ok(NewProviderAccount {
            account,
            credential,
            model_access: None,
        })
    }

    pub(crate) fn prepare_api_key_rotation(
        &self,
        current: LoadedCredential,
        material: Value,
    ) -> Result<PreparedCodexCredentialRotation, CodexCredentialAdminError> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Rotation {
            base_url: String,
            protocol: Option<ApiKeyProtocol>,
            transport: ResponsesTransport,
            api_key: Option<String>,
        }
        let rotation: Rotation = serde_json::from_value(material)
            .map_err(|_| CodexCredentialAdminError::InvalidInput)?;
        let CodexCredentialData::ApiKey(mut data) =
            CodexCredentialCodec::decode_complete(&current.credential)
                .map_err(|_| CodexCredentialAdminError::InvalidCredential)?
        else {
            return Err(CodexCredentialAdminError::InvalidCredential);
        };
        data.base_url = rotation.base_url;
        if let Some(protocol) = rotation.protocol {
            data.protocol = protocol;
        }
        data.transport = rotation.transport;
        if let Some(api_key) = rotation.api_key {
            data.api_key = api_key;
        }
        let credential = CodexCredentialCodec::encode_complete(CodexCredentialData::ApiKey(data))
            .map_err(|_| CodexCredentialAdminError::InvalidCredential)?;
        let profile = ProviderAccountUpdate {
            account_id: current.account.id().clone(),
            name: current.account.name().to_owned(),
            email: None,
            plan_type: None,
        };
        let credential = CredentialCasUpdate::new(
            current.account.id().clone(),
            current.account.revision(),
            profile.clone(),
            credential,
            false,
            None,
            None,
        )
        .map_err(|_| CodexCredentialAdminError::InvalidCredential)?
        .with_account_state(CredentialState::Ready, SystemTime::now(), None, None);
        Ok(PreparedCodexCredentialRotation {
            profile,
            credential,
            replacement_identity: None,
            refresh_guards: None,
        })
    }

    pub(crate) fn prepare_transport_update(
        &self,
        current: LoadedCredential,
        material: Value,
    ) -> Result<PreparedCodexCredentialRotation, CodexCredentialAdminError> {
        let connection: OAuthConnection = serde_json::from_value(material)
            .map_err(|_| CodexCredentialAdminError::InvalidInput)?;
        let mut data = CodexCredentialCodec::decode_complete(&current.credential)
            .map_err(|_| CodexCredentialAdminError::InvalidCredential)?;
        match &mut data {
            CodexCredentialData::OAuth(data) => data.transport = connection.transport,
            CodexCredentialData::Siwc(data) => data.transport = connection.transport,
            CodexCredentialData::ApiKey(_) => {
                return Err(CodexCredentialAdminError::InvalidCredential);
            }
        }
        let credential = CodexCredentialCodec::encode_complete(data)
            .map_err(|_| CodexCredentialAdminError::InvalidCredential)?;
        let profile = ProviderAccountUpdate {
            account_id: current.account.id().clone(),
            name: current.account.name().to_owned(),
            email: current.account.email().map(str::to_owned),
            plan_type: current.account.plan_type().map(str::to_owned),
        };
        let credential = CredentialCasUpdate::new(
            current.account.id().clone(),
            current.account.revision(),
            profile.clone(),
            credential,
            current.account.has_refresh_token(),
            current.account.access_token_expires_at(),
            current.account.next_refresh_at(),
        )
        .map_err(|_| CodexCredentialAdminError::InvalidCredential)?
        .preserving_profile()
        .preserving_access_token_expiry();
        Ok(PreparedCodexCredentialRotation {
            profile,
            credential,
            replacement_identity: None,
            refresh_guards: None,
        })
    }

    pub fn prepare_import(
        &self,
        input: ImportCodexOAuthCredential,
    ) -> Result<NewProviderAccount, CodexCredentialAdminError> {
        let account_id = ProviderAccountId::new(input.account_id)
            .map_err(|_| CodexCredentialAdminError::InvalidInput)?;
        let provider = ProviderKind::new(PROVIDER_NAME)
            .map_err(|_| CodexCredentialAdminError::InvalidInput)?;
        if input.name.trim().is_empty() {
            return Err(CodexCredentialAdminError::InvalidInput);
        }
        let access_token_expires_at = optional_time(input.verified_account.access_token_expires_at);
        let revision =
            CredentialRevision::new(1).map_err(|_| CodexCredentialAdminError::InvalidCredential)?;
        let upstream_user_id = input.verified_account.chatgpt_user_id.clone();
        let credential =
            CodexCredentialCodec::encode_new(&input.secret, &input.verified_account, Vec::new())
                .map_err(|_| CodexCredentialAdminError::InvalidCredential)?;
        let account = ProviderAccount::new(
            account_id,
            provider,
            input.name,
            Some(upstream_user_id),
            CODEX_AUTHENTICATION_KIND_OAUTH.to_owned(),
            revision,
            access_token_expires_at,
        )
        .with_profile(
            input.verified_account.email,
            Some(input.verified_account.chatgpt_account_id),
            input.verified_account.plan_type,
        )
        .with_account_facts(
            input.enabled,
            CredentialState::Ready,
            QuotaState::unknown(),
            None,
            None,
        )
        .with_refresh_schedule(
            input.secret.refresh_token.is_some(),
            optional_time(input.next_refresh_at),
        );
        Ok(NewProviderAccount {
            model_access: Default::default(),
            account,
            credential,
        })
    }

    /// 为已取得 OAuth access token、但资料尚未补全的账号创建最小记录
    ///
    /// 接受调用方已取得的身份投影；本方法不发起 usage/profile 请求
    pub(crate) fn prepare_unresolved_oauth(
        &self,
        input: UnresolvedCodexOAuthCredential,
    ) -> Result<NewProviderAccount, CodexCredentialAdminError> {
        let account_id = ProviderAccountId::new(input.account_id)
            .map_err(|_| CodexCredentialAdminError::InvalidInput)?;
        let provider = ProviderKind::new(PROVIDER_NAME)
            .map_err(|_| CodexCredentialAdminError::InvalidInput)?;
        let revision =
            CredentialRevision::new(1).map_err(|_| CodexCredentialAdminError::InvalidCredential)?;
        let CodexOAuthMetadata {
            email,
            chatgpt_plan_type: plan_type,
            chatgpt_user_id: upstream_user_id,
            chatgpt_account_id: upstream_account_id,
        } = input.metadata;
        let has_upstream_user_id = upstream_user_id.is_some();
        let credential = CodexCredentialCodec::encode_unresolved(&input.secret, input.registration)
            .map_err(|_| CodexCredentialAdminError::InvalidCredential)?;
        let account = ProviderAccount::new(
            account_id,
            provider,
            input.name,
            upstream_user_id,
            CODEX_AUTHENTICATION_KIND_OAUTH.to_owned(),
            revision,
            optional_time(input.access_token_expires_at),
        )
        .with_profile(email, upstream_account_id, plan_type)
        .with_account_facts(
            input.enabled,
            if has_upstream_user_id {
                CredentialState::Ready
            } else {
                CredentialState::Unknown
            },
            QuotaState::unknown(),
            (!has_upstream_user_id).then_some(AccountErrorReason::AccountUnverified),
            None,
        )
        .with_refresh_schedule(
            input.secret.refresh_token.is_some(),
            optional_time(input.next_refresh_at),
        );
        Ok(NewProviderAccount {
            model_access: Default::default(),
            account,
            credential,
        })
    }

    /// 严格输出可被 CPR 导入逻辑直接读取的 canonical 文档
    pub fn format_cpr_export(
        &self,
        items: Vec<LoadedCredential>,
    ) -> Result<CodexCprExportDocument, CodexCredentialAdminError> {
        if items.is_empty() || items.len() > MAX_BATCH {
            return Err(CodexCredentialAdminError::InvalidInput);
        }
        let mut ids = BTreeSet::new();
        let mut accounts = Vec::with_capacity(items.len());
        for item in items {
            let account = item.account;
            if account.provider().as_str() != PROVIDER_NAME || !ids.insert(account.id().clone()) {
                return Err(CodexCredentialAdminError::InvalidInput);
            }
            let data = CodexCredentialCodec::decode_complete(&item.credential)
                .map_err(|_| CodexCredentialAdminError::InvalidCredential)?;
            let expires = account.access_token_expires_at().map(DateTime::<Utc>::from);
            let next = account.next_refresh_at().map(DateTime::<Utc>::from);
            let (credentials, connection) = match data {
                CodexCredentialData::Siwc(data)
                    if account.authentication_kind() == super::SIWC
                        && account.has_refresh_token()
                        && account.upstream_user_id() == Some(data.subject.as_str()) =>
                {
                    (
                        json!({
                            "schemaVersion": data.schema_version,
                            "installationId": data.installation_id,
                            "clientId": data.client_id,
                            "subject": data.subject,
                            "accessToken": data.access_token,
                            "refreshToken": data.refresh_token,
                            "idToken": data.id_token,
                            "accessTokenExpiresAt": expires.ok_or(CodexCredentialAdminError::InvalidCredential)?,
                            "earliestRefreshAt": data.earliest_refresh_at,
                            "nextRefreshAt": next,
                            "scopes": data.scopes,
                        }),
                        Some(json!({"transport": data.transport})),
                    )
                }
                CodexCredentialData::ApiKey(data)
                    if account.authentication_kind() == CODEX_AUTHENTICATION_KIND_API_KEY =>
                {
                    (
                        json!({
                            "schemaVersion": data.schema_version,
                            "installationId": data.installation_id,
                            "apiKey": data.api_key,
                        }),
                        Some(json!({
                            "baseUrl": data.base_url,
                            "protocol": data.protocol,
                            "transport": data.transport,
                        })),
                    )
                }
                CodexCredentialData::OAuth(data)
                    if account.authentication_kind() == CODEX_AUTHENTICATION_KIND_OAUTH
                        && account.has_refresh_token() == data.refresh_token.is_some() =>
                {
                    let cookies: Vec<_> = data
                        .cookies
                        .iter()
                        .map(|cookie| {
                            json!({
                                "name": cookie.name,
                                "value": cookie.value,
                                "domain": cookie.domain,
                                "path": cookie.path,
                                "hostOnly": cookie.host_only,
                                "secure": cookie.secure,
                                "expiresAt": cookie.expires_at,
                            })
                        })
                        .collect();
                    let principal = data.principal.map(|p| {
                        json!({
                            "oauthSubject": p.oauth_subject,
                            "poid": p.poid,
                        })
                    });
                    let credentials = json!({
                        "schemaVersion": data.schema_version,
                        "installationId": data.installation_id,
                        "clientId": data.client_id,
                        "accessToken": data.access_token,
                        "refreshToken": data.refresh_token,
                        "idToken": data.id_token,
                        "accessTokenExpiresAt": expires,
                        "nextRefreshAt": next,
                        "scopes": data.scopes,
                        "principal": principal,
                        "cookies": cookies,
                    });
                    (credentials, Some(json!({"transport": data.transport})))
                }
                _ => return Err(CodexCredentialAdminError::InvalidCredential),
            };
            accounts.push(FileAccount::new(&account, credentials, connection));
        }
        Ok(CodexCprExportDocument { accounts })
    }

    /// 重新授权提供本次登录的身份；普通令牌续期只轮换凭据
    pub(crate) fn prepare_oauth_rotation(
        &self,
        current: LoadedCredential,
        secret: CodexOAuthSecret,
        authorization: Option<OAuthAuthorization>,
        access_token_expires_at: Option<DateTime<Utc>>,
        next_refresh_at: Option<DateTime<Utc>>,
    ) -> Result<PreparedCodexCredentialRotation, CodexCredentialAdminError> {
        if current.account.provider().as_str() != PROVIDER_NAME
            || current.account.authentication_kind() != CODEX_AUTHENTICATION_KIND_OAUTH
        {
            return Err(CodexCredentialAdminError::InvalidCredential);
        }
        let mut data = CodexCredentialCodec::decode_complete(&current.credential)
            .map_err(|_| CodexCredentialAdminError::InvalidCredential)?;
        let oauth = data
            .oauth_mut()
            .ok_or(CodexCredentialAdminError::InvalidCredential)?;
        let mut profile = ProviderAccountUpdate {
            account_id: current.account.id().clone(),
            name: current.account.name().to_owned(),
            email: current.account.email().map(str::to_owned),
            plan_type: current.account.plan_type().map(str::to_owned),
        };
        let reauthorization = authorization.is_some();
        let mut replacement_identity = None;
        if let Some(authorization) = authorization {
            oauth.client_id = Some(authorization.client_id);
            oauth.scopes = authorization.scopes;
            let metadata = authorization.metadata;
            let user_id = metadata
                .chatgpt_user_id
                .filter(|id| !id.trim().is_empty())
                .ok_or(CodexCredentialAdminError::InvalidCredential)?;
            if current.account.upstream_user_id() != Some(user_id.as_str())
                || current.account.upstream_account_id() != metadata.chatgpt_account_id.as_deref()
            {
                replacement_identity = Some(ProviderAccountIdentity::new(
                    user_id,
                    metadata.chatgpt_account_id,
                ));
                oauth.cookies.clear();
                oauth.principal = None;
            }
            profile.email = metadata.email;
            profile.plan_type = metadata.chatgpt_plan_type;
        }
        let same_access_token = oauth.access_token == *secret.access_token.expose_secret();
        oauth.access_token = secret.access_token.expose_secret().to_owned();
        oauth.refresh_token = secret
            .refresh_token
            .as_ref()
            .map(|value| value.expose_secret().to_owned());
        oauth.id_token = secret
            .id_token
            .as_ref()
            .map(|value| value.expose_secret().to_owned());
        let credential = CodexCredentialCodec::encode_complete(data)
            .map_err(|_| CodexCredentialAdminError::InvalidCredential)?;
        let credential = CredentialCasUpdate::new(
            current.account.id().clone(),
            current.account.revision(),
            profile.clone(),
            credential,
            secret.refresh_token.is_some(),
            optional_time(access_token_expires_at),
            optional_time(next_refresh_at),
        )
        .map_err(|_| CodexCredentialAdminError::InvalidCredential)?;
        let credential = if same_access_token {
            credential.preserving_access_token_expiry()
        } else {
            credential
        };
        Ok(PreparedCodexCredentialRotation {
            profile,
            credential: if reauthorization {
                credential
            } else {
                credential.preserving_profile()
            },
            replacement_identity,
            refresh_guards: None,
        })
    }
}

/// 有状态的 Codex 手工刷新边界；消费调用方刚读取的当前 credential 并准备 CAS
pub struct CodexCredentialAdminService {
    refresher: Arc<dyn TokenRefresher>,
    personal_access_token_client: Option<Arc<OpenAiTokenClient>>,
    leases: Arc<dyn ProviderLeasePort>,
    runtime_policy: Arc<dyn ProviderRuntimePolicyPort>,
    diagnostics: Arc<dyn gateway_core::diagnostics::OperationalDiagnostics>,
}

impl fmt::Debug for CodexCredentialAdminService {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CodexCredentialAdminService")
            .field("refresher", &"TokenRefresher")
            .field(
                "personal_access_token_client",
                &self.personal_access_token_client.is_some(),
            )
            .field("leases", &"ProviderLeasePort")
            .field("runtime_policy", &"ProviderRuntimePolicyPort")
            .finish()
    }
}

impl CodexCredentialAdminService {
    pub fn new(
        refresher: Arc<dyn TokenRefresher>,
        leases: Arc<dyn ProviderLeasePort>,
        runtime_policy: Arc<dyn ProviderRuntimePolicyPort>,
        diagnostics: Arc<dyn gateway_core::diagnostics::OperationalDiagnostics>,
    ) -> Self {
        Self {
            refresher,
            personal_access_token_client: None,
            leases,
            runtime_policy,
            diagnostics,
        }
    }

    /// 在生产组装时复用 OAuth auth client，为 at- 导入启用上游身份验证
    #[must_use]
    pub fn with_personal_access_token_client(mut self, client: Arc<OpenAiTokenClient>) -> Self {
        self.personal_access_token_client = Some(client);
        self
    }

    /// 调用方必须在取得租约后重新读取凭据，并让租约覆盖交换与提交
    pub(crate) async fn acquire_refresh_guards(
        &self,
        account: &ProviderAccount,
    ) -> Result<ProviderRefreshGuards, CodexCredentialAdminError> {
        let account_id = account.id();
        let expected_revision = account.revision();
        let policy = self
            .runtime_policy
            .load_refresh_policy()
            .await
            .map_err(|_| CodexCredentialAdminError::RefreshUnavailable)?;
        let capacity_guard = match self
            .leases
            .try_acquire(ProviderLeaseRequest::RefreshCapacity(
                ProviderRefreshCapacityRequest::new(policy.concurrency()),
            ))
            .await
            .map_err(|_| CodexCredentialAdminError::RefreshUnavailable)?
        {
            ProviderLeaseAcquisition::Acquired(guard) => guard,
            ProviderLeaseAcquisition::Busy { .. } => {
                return Err(CodexCredentialAdminError::RefreshLeaseUnavailable);
            }
        };
        let account_guard = match self
            .leases
            .try_acquire(ProviderLeaseRequest::Refresh(
                ProviderRefreshLeaseRequest::new(account_id.clone(), expected_revision),
            ))
            .await
            .map_err(|_| CodexCredentialAdminError::RefreshUnavailable)?
        {
            ProviderLeaseAcquisition::Acquired(guard) => guard,
            ProviderLeaseAcquisition::Busy { .. } => {
                return Err(CodexCredentialAdminError::RefreshLeaseUnavailable);
            }
        };
        Ok(ProviderRefreshGuards {
            _capacity: capacity_guard,
            _account: account_guard,
        })
    }

    /// 官方 RT exchange；结果由 App 在同一 revision/audit 事务中提交
    pub(crate) async fn manual_refresh(
        &self,
        current: LoadedCredential,
        guards: ProviderRefreshGuards,
    ) -> Result<PreparedCodexCredentialRotation, CodexCredentialAdminError> {
        let account_id = current.account.id().clone();
        if current.account.provider().as_str() != PROVIDER_NAME {
            return Err(CodexCredentialAdminError::NotFound);
        }
        let data = CodexCredentialCodec::decode_complete(&current.credential)
            .map_err(|_| CodexCredentialAdminError::InvalidCredential)?;
        if data.authentication_kind() != current.account.authentication_kind() {
            return Err(CodexCredentialAdminError::InvalidCredential);
        }
        if let CodexCredentialData::Siwc(data) = data {
            let grant = super::siwc::refresh(data, current.account.outbound_proxy())
                .await
                .map_err(map_refresh_failure)?;
            let mut prepared = grant.rotation(&current.account)?;
            prepared.refresh_guards = Some(guards);
            return Ok(prepared);
        }
        let runtime = data.into_runtime();
        let oauth = runtime
            .authentication
            .oauth()
            .ok_or(CodexCredentialAdminError::MissingRefreshToken)?;
        let refresh_token = oauth
            .refresh_token
            .as_ref()
            .ok_or(CodexCredentialAdminError::MissingRefreshToken)?;
        let tokens = self
            .refresher
            .refresh_with_proxy(
                refresh_token.expose_secret(),
                current.account.outbound_proxy(),
            )
            .await;
        let tokens = match tokens {
            Ok(tokens) => tokens,
            Err(error) => {
                super::diagnostics::record_refresh_failure(
                    self.diagnostics.as_ref(),
                    &current.account,
                    "manual_refresh",
                    &error,
                )
                .await;
                return Err(map_refresh_failure(error));
            }
        };
        let access_token_expires_at = match tokens.access_token.as_deref() {
            Some(access_token) => parse_access_token_expiration(access_token),
            None => current
                .account
                .access_token_expires_at()
                .map(DateTime::<Utc>::from),
        };
        let secret = CodexOAuthSecret {
            access_token: tokens
                .access_token
                .map(SecretString::from)
                .unwrap_or_else(|| oauth.access_token.clone()),
            refresh_token: tokens
                .refresh_token
                .map(SecretString::from)
                .or_else(|| oauth.refresh_token.clone()),
            id_token: tokens
                .id_token
                .map(SecretString::from)
                .or_else(|| oauth.id_token.clone()),
        };
        Self::record_recovery_log(
            CodexOAuthRecoveryOperation::ManualRefresh,
            Some(account_id.as_str()),
            &secret,
        );
        // 正常预刷新由 worker 读取当时的 runtime policy 动态判断；这里仅清除
        // 之前瞬态失败留下的 retry-not-before
        let next_refresh_at = None;
        let mut prepared = CodexCredentialAdmin.prepare_oauth_rotation(
            current,
            secret,
            None,
            access_token_expires_at,
            next_refresh_at,
        )?;
        prepared.refresh_guards = Some(guards);
        Ok(prepared)
    }

    /// 将各类导入凭据归一为 `NewProviderAccount`，由同一写入路径绑定代理和模型策略
    ///
    /// OAuth 导入先取得 access token（直接提供或 RT exchange），再按官方
    /// `parse_chatgpt_jwt_claims` 从 ID token/access token 本地投影账号资料
    /// at- PAT 使用 whoami 取得身份，并丢弃不适用的 RT、ID token 和刷新计划
    pub async fn prepare_import_document_with_proxy(
        &self,
        payload: Value,
        default_proxy: Option<&gateway_core::account::OutboundProxy>,
    ) -> Result<PreparedCodexAccountImport, CodexCredentialAdminError> {
        if serde_json::to_vec(&payload)
            .map_err(|_| CodexCredentialAdminError::InvalidInput)?
            .len()
            > MAX_IMPORT_DOCUMENT_BYTES
        {
            return Err(CodexCredentialAdminError::InvalidInput);
        }
        let candidates = parse_import_document(&payload, default_proxy)?;
        if candidates.is_empty() || candidates.len() > MAX_BATCH {
            return Err(CodexCredentialAdminError::InvalidInput);
        }
        let mut accounts = Vec::with_capacity(candidates.len());
        for candidate in candidates {
            let mut prepared = match candidate.authentication {
                ParsedCodexAuthentication::ApiKey(data) => CodexCredentialAdmin.prepare_api_key(
                    format!("acct_{}", Uuid::now_v7().simple()),
                    candidate.name.unwrap_or_else(|| "密钥账号".to_owned()),
                    data,
                )?,
                ParsedCodexAuthentication::Siwc(auth) => super::siwc::Grant {
                    expires_at: auth.access_token_expires_at.into(),
                    next_refresh_at: auth
                        .next_refresh_at
                        .max(auth.credentials.earliest_refresh_at)
                        .map(SystemTime::from),
                    data: auth.credentials,
                    email: candidate.email,
                }
                .create(candidate.name.unwrap_or_default())?,
                ParsedCodexAuthentication::OAuth(authentication) => {
                    self.prepare_oauth_import(
                        authentication,
                        candidate.name.or(candidate.email),
                        candidate.outbound_proxy.as_ref(),
                    )
                    .await?
                }
            };
            prepared.model_access = candidate.model_access;
            prepared.account = prepared
                .account
                .with_outbound_proxy(candidate.outbound_proxy);
            accounts.push(prepared);
        }
        Ok(PreparedCodexAccountImport { accounts })
    }

    async fn prepare_oauth_import(
        &self,
        authentication: ParsedOAuthAuthentication,
        name: Option<String>,
        proxy: Option<&gateway_core::account::OutboundProxy>,
    ) -> Result<NewProviderAccount, CodexCredentialAdminError> {
        let account_id = format!("acct_{}", Uuid::now_v7().simple());
        let typed_account_id = ProviderAccountId::new(account_id.clone())
            .map_err(|_| CodexCredentialAdminError::InvalidInput)?;
        let (mut secret, mut access_token_expires_at) = self
            .resolve_import_tokens(
                &typed_account_id,
                authentication.access_token,
                authentication.refresh_token,
                authentication.id_token,
                proxy,
            )
            .await?;
        let metadata = if secret
            .access_token
            .expose_secret()
            .trim()
            .starts_with("at-")
        {
            let token = secret.access_token.expose_secret().trim();
            let metadata = self
                .personal_access_token_client
                .as_ref()
                .ok_or(PersonalAccessTokenError::Unavailable)?
                .personal_access_token_metadata(token, proxy)
                .await?;
            secret = CodexOAuthSecret {
                access_token: SecretString::from(token),
                refresh_token: None,
                id_token: None,
            };
            access_token_expires_at = None;
            metadata
        } else {
            // 普通 OAuth 仍按 ID token、access token 的顺序投影，不调用 whoami
            let id_metadata = secret
                .id_token
                .as_ref()
                .and_then(|token| parse_chatgpt_jwt_claims(token.expose_secret()).ok())
                .unwrap_or_default();
            id_metadata.with_access_token_fallback(&secret.access_token)
        };
        let can_refresh = secret.refresh_token.is_some();
        if !secret.access_token.expose_secret().starts_with("at-") {
            access_token_expires_at =
                access_token_expires_at.or(authentication.access_token_expires_at);
            if !can_refresh && access_token_expires_at.is_some_and(|at| at <= Utc::now()) {
                return Err(CodexCredentialAdminError::InvalidCredential);
            }
        }
        CodexCredentialAdmin.prepare_unresolved_oauth(UnresolvedCodexOAuthCredential {
            account_id,
            name: name
                .or_else(|| metadata.email.clone())
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| "Codex OAuth".to_owned()),
            registration: authentication.registration.unwrap_or_else(|| {
                super::codec::OAuthRegistration::new(Uuid::new_v4().to_string())
            }),
            secret,
            metadata,
            access_token_expires_at,
            next_refresh_at: authentication.next_refresh_at.filter(|_| can_refresh),
            enabled: true,
        })
    }

    async fn resolve_import_tokens(
        &self,
        account_id: &ProviderAccountId,
        access_token: Option<String>,
        refresh_token: Option<String>,
        id_token: Option<String>,
        proxy: Option<&gateway_core::account::OutboundProxy>,
    ) -> Result<(CodexOAuthSecret, Option<DateTime<Utc>>), CodexCredentialAdminError> {
        let id_token = id_token.map(SecretString::from);
        if let Some(access_token) = access_token {
            let access_token_expires_at = parse_access_token_expiration(&access_token);
            // 已知过期且无法刷新的 AT 不能产生可用账号
            if refresh_token.is_none()
                && access_token_expires_at
                    .as_ref()
                    .is_some_and(|expires_at| expires_at <= &Utc::now())
            {
                return Err(CodexCredentialAdminError::InvalidCredential);
            }
            let secret = CodexOAuthSecret {
                access_token: SecretString::from(access_token),
                refresh_token: refresh_token.map(SecretString::from),
                id_token,
            };
            Self::record_recovery_log(
                CodexOAuthRecoveryOperation::ImportDirect,
                Some(account_id.as_str()),
                &secret,
            );
            return Ok((secret, access_token_expires_at));
        }
        let refresh_token = refresh_token.ok_or(CodexCredentialAdminError::InvalidCredential)?;
        let tokens = self
            .refresher
            .refresh_with_proxy(&refresh_token, proxy)
            .await
            .map_err(map_refresh_failure)?;
        let access_token = tokens
            .access_token
            .ok_or(CodexCredentialAdminError::InvalidCredential)?;
        let access_token_expires_at = parse_access_token_expiration(&access_token);
        let secret = CodexOAuthSecret {
            access_token: SecretString::from(access_token),
            // RT 未轮换时仍保留导入提供的 RT，保证本次补全不会丢失后续刷新能力
            refresh_token: tokens
                .refresh_token
                .map(SecretString::from)
                .or_else(|| Some(SecretString::from(refresh_token))),
            id_token: tokens.id_token.map(SecretString::from).or(id_token),
        };
        Self::record_recovery_log(
            CodexOAuthRecoveryOperation::ImportRefreshToken,
            Some(account_id.as_str()),
            &secret,
        );
        Ok((secret, access_token_expires_at))
    }

    fn record_recovery_log(
        operation: CodexOAuthRecoveryOperation,
        account_id: Option<&str>,
        secret: &CodexOAuthSecret,
    ) {
        record_oauth_recovery(
            operation,
            account_id,
            secret.access_token.expose_secret(),
            secret
                .refresh_token
                .as_ref()
                .map(ExposeSecret::expose_secret),
        );
    }
}

fn optional_time(value: Option<chrono::DateTime<chrono::Utc>>) -> Option<SystemTime> {
    value.map(SystemTime::from)
}

fn map_refresh_failure(error: RefreshFailure) -> CodexCredentialAdminError {
    match error {
        RefreshFailure::InvalidGrant { message, upstream } => {
            CodexCredentialAdminError::RefreshRejected {
                code: upstream
                    .as_ref()
                    .and_then(|failure| failure.code())
                    .map(str::to_owned),
                message,
            }
        }
        RefreshFailure::Banned { message, .. } => {
            CodexCredentialAdminError::AccountBanned { message }
        }
        RefreshFailure::RetryableTransport { .. } => CodexCredentialAdminError::RefreshUnavailable,
        // Worker 的 Transport 分类还承担 401 退避；管理提示只按已收到的响应事实细分，
        // 不改变后台刷新策略，也不把明确失败响应误报为租约冲突或执行结果未知
        RefreshFailure::Transport {
            message, upstream, ..
        } => match upstream {
            Some(upstream) => CodexCredentialAdminError::RefreshUpstream {
                status: upstream.status(),
                code: upstream.code().map(str::to_owned),
                message,
            },
            None => CodexCredentialAdminError::RefreshAmbiguous { message },
        },
    }
}

fn parse_import_document(
    payload: &Value,
    default_proxy: Option<&gateway_core::account::OutboundProxy>,
) -> Result<Vec<ParsedCodexImportAccount>, CodexCredentialAdminError> {
    let payload = payload
        .get("data")
        .filter(|data| data.get("accounts").is_some())
        .unwrap_or(payload);
    let mut accounts = Vec::new();
    for value in import_account_values(payload)? {
        if !is_codex_import_candidate(value) {
            continue;
        }
        let mut account = parse_codex_import_account(value)?;
        account.outbound_proxy = if ["outboundProxyUrl", "outbound_proxy_url", "proxy_key"]
            .iter()
            .any(|field| value.get(field).is_some())
        {
            import_proxy(payload, value)?
        } else {
            default_proxy.cloned()
        };
        accounts.push(account);
    }
    Ok(accounts)
}

fn parse_codex_import_account(
    value: &Value,
) -> Result<ParsedCodexImportAccount, CodexCredentialAdminError> {
    let credentials = value.get("credentials").unwrap_or(value);
    Ok(ParsedCodexImportAccount {
        model_access: value
            .get("modelAccess")
            .map(|value| serde_json::from_value(value.clone()))
            .transpose()
            .map_err(|_| CodexCredentialAdminError::InvalidInput)?,
        name: first_string(value, &["name", "label"]),
        email: first_string(value, &["email"]).or_else(|| first_string(credentials, &["email"])),
        authentication: if value.get("authenticationKind").is_some()
            || credentials.get("schemaVersion").is_some()
        {
            parse_file_authentication(value)?
        } else if value.get("authentication_kind").and_then(Value::as_str) == Some(super::SIWC) {
            return Err(CodexCredentialAdminError::InvalidCredential);
        } else if is_api_key_import(value) {
            ParsedCodexAuthentication::ApiKey(parse_api_key_import(value)?)
        } else {
            ParsedCodexAuthentication::OAuth(parse_oauth_import_tokens(value)?)
        },
        outbound_proxy: None,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct OAuthFileCredentials {
    schema_version: u32,
    installation_id: String,
    client_id: Option<String>,
    scopes: Option<Vec<String>>,
    access_token: String,
    refresh_token: Option<String>,
    id_token: Option<String>,
    access_token_expires_at: Option<DateTime<Utc>>,
    next_refresh_at: Option<DateTime<Utc>>,
    // 身份与会话快照只供管理员查阅，不能由文件注入到上游请求
    #[serde(rename = "principal")]
    _principal: Option<serde::de::IgnoredAny>,
    #[serde(rename = "cookies")]
    _cookies: Option<serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct SiwcFileCredentials {
    schema_version: u32,
    installation_id: String,
    client_id: String,
    subject: String,
    access_token: String,
    refresh_token: String,
    id_token: Option<String>,
    scopes: Vec<String>,
    access_token_expires_at: DateTime<Utc>,
    earliest_refresh_at: Option<DateTime<Utc>>,
    next_refresh_at: Option<DateTime<Utc>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct KeyFileCredentials {
    schema_version: u32,
    installation_id: String,
    api_key: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct KeyConnection {
    base_url: String,
    protocol: ApiKeyProtocol,
    transport: ResponsesTransport,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OAuthConnection {
    transport: ResponsesTransport,
}

fn parse_file_authentication(
    value: &Value,
) -> Result<ParsedCodexAuthentication, CodexCredentialAdminError> {
    const INVALID: CodexCredentialAdminError = CodexCredentialAdminError::InvalidCredential;
    match value.get("authenticationKind").and_then(Value::as_str) {
        Some(super::SIWC) => {
            let entry = FileAccount::<SiwcFileCredentials, OAuthConnection>::deserialize(value)
                .map_err(|_| INVALID)?;
            let data = entry.credentials;
            if entry.user_id.as_deref() != Some(data.subject.as_str()) {
                return Err(INVALID);
            }
            Ok(ParsedCodexAuthentication::Siwc(CodexCprSiwcAuthorization {
                credentials: super::SiwcCredential {
                    transport: entry
                        .connection
                        .map_or_else(ResponsesTransport::oauth_default, |c| c.transport),
                    schema_version: data.schema_version,
                    installation_id: data.installation_id,
                    client_id: data.client_id,
                    subject: data.subject,
                    access_token: data.access_token,
                    refresh_token: data.refresh_token,
                    id_token: data.id_token,
                    scopes: data.scopes,
                    earliest_refresh_at: data.earliest_refresh_at,
                },
                access_token_expires_at: data.access_token_expires_at,
                next_refresh_at: data.next_refresh_at,
            }))
        }
        Some(CODEX_AUTHENTICATION_KIND_API_KEY) => {
            let entry = FileAccount::<KeyFileCredentials, KeyConnection>::deserialize(value)
                .map_err(|_| INVALID)?;
            let Some(connection) = entry.connection else {
                return Err(INVALID);
            };
            Ok(ParsedCodexAuthentication::ApiKey(ApiKeyCredentialData {
                schema_version: entry.credentials.schema_version,
                installation_id: entry.credentials.installation_id,
                api_key: entry.credentials.api_key,
                base_url: connection.base_url,
                protocol: connection.protocol,
                transport: connection.transport,
            }))
        }
        Some(CODEX_AUTHENTICATION_KIND_OAUTH) => {
            let entry = FileAccount::<OAuthFileCredentials, OAuthConnection>::deserialize(value)
                .map_err(|_| INVALID)?;
            let Some(connection) = entry.connection else {
                return Err(INVALID);
            };
            let data = entry.credentials;
            if data.schema_version != CREDENTIAL_SCHEMA_VERSION
                || data.access_token.trim().is_empty()
            {
                return Err(INVALID);
            }
            Ok(ParsedCodexAuthentication::OAuth(
                ParsedOAuthAuthentication {
                    registration: Some(super::codec::OAuthRegistration {
                        installation_id: data.installation_id,
                        client_id: data.client_id,
                        scopes: data.scopes,
                        transport: connection.transport,
                    }),
                    access_token: Some(data.access_token),
                    refresh_token: data.refresh_token,
                    id_token: data.id_token,
                    access_token_expires_at: data.access_token_expires_at,
                    next_refresh_at: data.next_refresh_at,
                },
            ))
        }
        _ => Err(INVALID),
    }
}

fn import_proxy(
    payload: &Value,
    account: &Value,
) -> Result<Option<gateway_core::account::OutboundProxy>, CodexCredentialAdminError> {
    let invalid = || CodexCredentialAdminError::InvalidInput;
    if let Some(value) = account
        .get("outbound_proxy_url")
        .or_else(|| account.get("outboundProxyUrl"))
        .filter(|value| !value.is_null())
    {
        let text = value.as_str().ok_or_else(invalid)?;
        if text.is_empty() {
            return Ok(None);
        }
        return gateway_core::account::OutboundProxy::parse(text)
            .map(Some)
            .map_err(|_| invalid());
    }
    let Some(key) = account.get("proxy_key").filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let key = key
        .as_str()
        .filter(|key| !key.is_empty())
        .ok_or_else(invalid)?;
    let proxies = payload
        .get("proxies")
        .and_then(Value::as_array)
        .ok_or_else(invalid)?;
    let mut matches = proxies
        .iter()
        .filter(|proxy| proxy.get("proxy_key").and_then(Value::as_str) == Some(key));
    let proxy = matches.next().ok_or_else(invalid)?;
    if matches.next().is_some()
        || proxy
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|value| value != "active")
        || proxy
            .get("expires_at")
            .is_some_and(|value| !value.is_null())
        || proxy
            .get("fallback_mode")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.is_empty() && value != "none")
    {
        return Err(invalid());
    }
    let text = |field| proxy.get(field).and_then(Value::as_str).ok_or_else(invalid);
    let scheme = text("protocol")?;
    // 导入的 SOCKS 代理使用远端 DNS，避免改为本地解析目标地址
    let scheme = if scheme == "socks5" {
        "socks5h"
    } else {
        scheme
    };
    let mut url = url::Url::parse(&format!("{scheme}://localhost")).map_err(|_| invalid())?;
    let host = text("host")?;
    if let Ok(address) = host.parse::<std::net::IpAddr>() {
        url.set_ip_host(address).map_err(|_| invalid())?;
    } else {
        url.set_host(Some(host)).map_err(|_| invalid())?;
    }
    let port = proxy
        .get("port")
        .and_then(Value::as_u64)
        .and_then(|port| u16::try_from(port).ok())
        .filter(|port| *port != 0)
        .ok_or_else(invalid)?;
    url.set_port(Some(port)).map_err(|_| invalid())?;
    url.set_username(proxy.get("username").and_then(Value::as_str).unwrap_or(""))
        .map_err(|_| invalid())?;
    url.set_password(proxy.get("password").and_then(Value::as_str))
        .map_err(|_| invalid())?;
    gateway_core::account::OutboundProxy::parse(url.as_str())
        .map(Some)
        .map_err(|_| invalid())
}

fn import_account_values(payload: &Value) -> Result<Vec<&Value>, CodexCredentialAdminError> {
    if let Some(accounts) = payload.get("accounts") {
        return accounts
            .as_array()
            .map(|accounts| accounts.iter().collect())
            .ok_or(CodexCredentialAdminError::InvalidInput);
    }
    if let Some(accounts) = payload.as_array() {
        return Ok(accounts.iter().collect());
    }
    Ok(vec![payload])
}

fn parse_oauth_import_tokens(
    value: &Value,
) -> Result<ParsedOAuthAuthentication, CodexCredentialAdminError> {
    let mut access_token = None;
    let mut refresh_token = None;
    let mut id_token = None;
    let mut pending = vec![value];
    while let Some(current) = pending.pop() {
        match current {
            Value::Object(object) => {
                for (key, value) in object {
                    let token = match key.as_str() {
                        "accessToken"
                        | "access_token"
                        | "personal_access_token"
                        | "personalAccessToken" => &mut access_token,
                        "refreshToken" | "refresh_token" => &mut refresh_token,
                        "idToken" | "id_token" => &mut id_token,
                        _ => {
                            pending.push(value);
                            continue;
                        }
                    };
                    if let Some(value) = value.as_str() {
                        *token = Some(value.to_owned());
                    }
                }
            }
            Value::Array(values) => pending.extend(values),
            _ => {}
        }
    }
    if access_token.is_none() && refresh_token.is_none() {
        return Err(CodexCredentialAdminError::InvalidCredential);
    }
    Ok(ParsedOAuthAuthentication {
        registration: None,
        access_token_expires_at: None,
        next_refresh_at: None,
        access_token,
        refresh_token,
        id_token,
    })
}

fn is_codex_import_candidate(value: &Value) -> bool {
    let Some(account) = value.as_object() else {
        return false;
    };
    if let Some(provider) = account
        .get("platform")
        .or_else(|| account.get("provider"))
        .and_then(Value::as_str)
    {
        return provider.eq_ignore_ascii_case("openai") || provider.eq_ignore_ascii_case("codex");
    }
    account
        .get("type")
        .and_then(Value::as_str)
        .is_none_or(|kind| {
            kind.eq_ignore_ascii_case("openai")
                || kind.eq_ignore_ascii_case("codex")
                || kind.eq_ignore_ascii_case("oauth")
                || kind.eq_ignore_ascii_case("api_key")
                || kind.eq_ignore_ascii_case("apikey")
        })
}

fn first_string(value: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|key| value.get(key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn is_api_key_import(value: &Value) -> bool {
    value
        .get("authentication_kind")
        .or_else(|| value.get("type"))
        .and_then(Value::as_str)
        .is_some_and(|kind| matches!(kind, "api_key" | "apikey"))
}

fn parse_api_key_import(value: &Value) -> Result<ApiKeyCredentialData, CodexCredentialAdminError> {
    let credentials = value.get("credentials").unwrap_or(value);
    let external = value.get("type").and_then(Value::as_str) == Some("apikey");
    let mut base_url = first_string(credentials, &["base_url"])
        .or_else(|| external.then(|| "https://api.openai.com/v1".to_owned()))
        .ok_or(CodexCredentialAdminError::InvalidInput)?;
    if external {
        if crate::transport::parse_upstream_base_url(&base_url).is_none() {
            return Err(CodexCredentialAdminError::InvalidInput);
        }
        // 外部账号的 base_url 可含服务根、版本前缀或完整 Responses 端点，仅在导入边界归一化
        base_url = base_url.trim_end_matches('/').to_owned();
        if let Some(prefix) = base_url.strip_suffix("/responses") {
            base_url = prefix.to_owned();
        } else if !sub2api_version_suffix(&base_url) {
            base_url.push_str("/v1");
        }
        // 不静默丢失会改变协议、身份请求头或模型映射的外部设置
        for field in [
            "model_mapping",
            "compact_model_mapping",
            "custom_headers",
            "header_overrides",
            "force_model",
            "responses_websockets",
            "api_base_urls",
        ] {
            if credentials.get(field).is_some_and(external_option_enabled) {
                return Err(CodexCredentialAdminError::InvalidInput);
            }
        }
        if credentials
            .get("api_protocol")
            .and_then(Value::as_str)
            .is_some_and(|protocol| !protocol.is_empty() && protocol != "responses")
        {
            return Err(CodexCredentialAdminError::InvalidInput);
        }
        if value
            .get("extra")
            .and_then(Value::as_object)
            .is_some_and(|extra| {
                extra.iter().any(|(key, value)| {
                    (key.starts_with("openai_") || key == "header_overrides")
                        && external_option_enabled(value)
                })
            })
        {
            return Err(CodexCredentialAdminError::InvalidInput);
        }
    }
    let data = ApiKeyCredentialData {
        schema_version: CREDENTIAL_SCHEMA_VERSION,
        installation_id: uuid::Uuid::new_v4().to_string(),
        base_url,
        protocol: credentials
            .get("protocol")
            .map(|value| serde_json::from_value(value.clone()))
            .transpose()
            .map_err(|_| CodexCredentialAdminError::InvalidInput)?
            .unwrap_or_default(),
        api_key: first_string(credentials, &["api_key"])
            .ok_or(CodexCredentialAdminError::InvalidCredential)?,
        transport: credentials
            .get("transport")
            .map(|v| serde_json::from_value(v.clone()))
            .transpose()
            .map_err(|_| CodexCredentialAdminError::InvalidInput)?
            .unwrap_or_default(),
    };
    if !data.validate() {
        return Err(CodexCredentialAdminError::InvalidCredential);
    }
    Ok(data)
}

fn external_option_enabled(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => false,
        Value::Object(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::String(value) => !matches!(value.as_str(), "" | "off"),
        _ => true,
    }
}

fn sub2api_version_suffix(base_url: &str) -> bool {
    let Some(segment) = base_url.rsplit('/').next() else {
        return false;
    };
    let segment = segment.to_ascii_lowercase();
    let Some(version) = segment.strip_prefix('v') else {
        return false;
    };
    let digits = version.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return false;
    }
    let suffix = &version[digits..];
    suffix.is_empty()
        || ["alpha", "beta", "preview"]
            .iter()
            .any(|prefix| suffix.starts_with(prefix))
        || suffix.strip_prefix('.').is_some_and(|minor| {
            !minor.is_empty() && minor.bytes().all(|byte| byte.is_ascii_digit())
        })
}
