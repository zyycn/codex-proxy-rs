//! OpenAI 凭据管理的输入、写入命令与服务依赖
//!
//! Provider 准备写入内容和刷新租约，Admin 组织提交，Store 原子写入凭据与审计

mod command;
mod document;
mod import;
mod refresh;

use std::fmt;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use gateway_admin::model::credential_file::FileAccount;
use gateway_core::account::{
    CredentialCasUpdate, NewProviderAccount, ProviderAccountIdentity, ProviderAccountUpdate,
};
use gateway_core::provider_ports::{
    ProviderLeaseGuard, ProviderLeasePort, ProviderRuntimePolicyPort,
};
use secrecy::ExposeSecret;
use serde::Serialize;
use serde_json::Value;
use thiserror::Error;

use super::recovery_log::{CodexOAuthRecoveryOperation, record_oauth_recovery};
use super::token_client::{
    OpenAiTokenClient, PersonalAccessTokenError, RefreshFailure, TokenRefresher,
};
use super::types::{CodexAccountProfile, CodexOAuthMetadata, CodexOAuthSecret};

const PROVIDER_NAME: &str = "openai";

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

/// 无状态的 Codex Admin command preparer
#[derive(Debug, Default, Clone, Copy)]
pub struct CodexCredentialAdmin;

/// 导入时验证身份，手动刷新时持有租约并准备凭据更新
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
