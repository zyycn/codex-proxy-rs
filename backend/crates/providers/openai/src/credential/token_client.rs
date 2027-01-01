//! OpenAI OAuth token exchange 与 Codex PAT 验证的 Reqwest 适配器

use super::types::{CodexOAuthMetadata, CodexOAuthSecret};
use crate::profile::CodexWireProfileState;

use crate::transport::{
    headers::build_codex_profile_headers,
    tls::{build_reqwest_client_with_custom_ca, ensure_rustls_provider},
};
use async_trait::async_trait;
use gateway_core::provider_ports::ProviderRuntimePolicyPort;
use gateway_egress::AccountEgress;
use reqwest::{Client, StatusCode, redirect::Policy};
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

const MAX_OAUTH_RESPONSE_BYTES: usize = 64 * 1024;
const TOKEN_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
// 总期限为连接后的响应留出预算，避免先于连接期限触发而丢失连接失败分类
const TOKEN_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// Codex Desktop 使用的官方 OAuth public client
pub const OFFICIAL_CODEX_OAUTH_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
/// Codex Desktop 使用的官方 token endpoint
pub const OFFICIAL_CODEX_TOKEN_ENDPOINT: &str = "https://auth.openai.com/oauth/token";
/// Codex Desktop loopback callback；管理员复制完整回调 URL 交回固定 complete API
pub const OFFICIAL_CODEX_REDIRECT_URI: &str = "http://127.0.0.1:1455/auth/callback";
const PERSONAL_ACCESS_TOKEN_WHOAMI_PATH: &str = "/api/accounts/v1/user-auth-credential/whoami";

/// PAT 验证失败；不保留令牌、响应体或可能包含秘密的底层 HTTP 错误
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PersonalAccessTokenError {
    #[error("Codex PAT must be a non-empty at- token without whitespace or control characters")]
    InvalidToken,
    #[error(
        "Codex PAT was rejected by OpenAI; it may be invalid, expired, revoked, or lack permission"
    )]
    Rejected,
    #[error("Codex PAT validation is unavailable; retry later")]
    Unavailable,
    #[error("OpenAI returned an invalid Codex PAT identity response")]
    InvalidResponse,
}

// 与 Codex personal_access_token.rs 一致：email 可缺失，其余身份字段必填
#[derive(Deserialize)]
struct PersonalAccessTokenResponse {
    email: Option<String>,
    chatgpt_user_id: String,
    chatgpt_account_id: String,
    chatgpt_plan_type: String,
    chatgpt_account_is_fedramp: bool,
}

/// Token 刷新成功后得到的认证材料
#[derive(Clone)]
pub struct TokenPair {
    /// 官方刷新响应省略时由持久化调用方保留当前 access token
    pub access_token: Option<String>,
    /// 官方刷新响应省略时由持久化调用方保留当前 refresh token
    pub refresh_token: Option<String>,
    /// 官方刷新响应省略时由持久化调用方保留当前 ID token
    pub id_token: Option<String>,
}

impl fmt::Debug for TokenPair {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TokenPair")
            .field(
                "access_token",
                &self.access_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("id_token", &self.id_token.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

/// Codex token 刷新的稳定失败分类
#[derive(Clone, thiserror::Error)]
pub enum RefreshFailure {
    #[error("refresh token is invalid or expired")]
    InvalidGrant {
        message: Option<String>,
        upstream: Option<Box<RefreshUpstreamFailure>>,
    },
    #[error("account is banned")]
    Banned {
        message: Option<String>,
        upstream: Option<Box<RefreshUpstreamFailure>>,
    },
    #[error("refresh transport failed before server processing")]
    RetryableTransport {
        message: String,
        #[source]
        source: Option<gateway_core::error::ErrorSource>,
        redacted: bool,
    },
    #[error("refresh transport failed after possible server processing")]
    Transport {
        message: Option<String>,
        upstream: Option<Box<RefreshUpstreamFailure>>,
        #[source]
        source: Option<gateway_core::error::ErrorSource>,
        redacted: bool,
    },
}

impl fmt::Debug for RefreshFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RefreshFailure")
            .field("classification", &self.classification())
            .field("message", &self.message().map(|_| "<redacted>"))
            .field("upstream", &self.upstream())
            .finish()
    }
}

impl RefreshFailure {
    #[must_use]
    pub fn message(&self) -> Option<&str> {
        match self {
            Self::InvalidGrant { message, .. }
            | Self::Banned { message, .. }
            | Self::Transport { message, .. } => message.as_deref(),
            Self::RetryableTransport { message, .. } => Some(message),
        }
    }

    #[must_use]
    pub fn upstream(&self) -> Option<&RefreshUpstreamFailure> {
        match self {
            Self::InvalidGrant { upstream, .. }
            | Self::Banned { upstream, .. }
            | Self::Transport { upstream, .. } => upstream.as_deref(),
            Self::RetryableTransport { .. } => None,
        }
    }

    pub(crate) fn redacted(&self) -> bool {
        self.upstream()
            .is_some_and(RefreshUpstreamFailure::redacted)
            || match self {
                Self::RetryableTransport { redacted, .. } | Self::Transport { redacted, .. } => {
                    *redacted
                }
                _ => false,
            }
    }

    fn redact_refresh_token(&mut self, secret: &str) {
        if secret.is_empty() {
            return;
        }
        match self {
            Self::InvalidGrant { message, upstream }
            | Self::Banned { message, upstream }
            | Self::Transport {
                message, upstream, ..
            } => {
                if let Some(message) = message {
                    *message = message.replace(secret, "[REDACTED]");
                }
                if let Some(upstream) = upstream {
                    for value in [&mut upstream.body]
                        .into_iter()
                        .chain(upstream.code.iter_mut())
                        .chain(upstream.error_type.iter_mut())
                    {
                        if value.contains(secret) {
                            *value = value.replace(secret, "[REDACTED]");
                            upstream.redacted = true;
                        }
                    }
                }
            }
            Self::RetryableTransport { .. } => {}
        }
    }

    #[must_use]
    pub const fn classification(&self) -> &'static str {
        match self {
            Self::InvalidGrant { .. } => "invalid-grant",
            Self::Banned { .. } => "account-banned",
            Self::RetryableTransport { .. } => "transport-not-sent",
            Self::Transport { .. } => "transport-ambiguous",
        }
    }
}

/// 当前 OAuth 刷新请求收到的完整非成功响应
///
/// 原文只进入受控诊断详情；普通日志不展开正文或任意上游值
#[derive(Clone, PartialEq, Eq)]
pub struct RefreshUpstreamFailure {
    status: u16,
    code: Option<String>,
    error_type: Option<String>,
    body: String,
    redacted: bool,
}

impl RefreshUpstreamFailure {
    fn new(status: StatusCode, body: &[u8], error: Option<&RefreshErrorResponse>) -> Self {
        let mut text = String::from_utf8_lossy(body).into_owned();
        let redacted = if let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(body) {
            let changed = redact_oauth_tokens(&mut value);
            if changed {
                text = value.to_string();
            }
            changed
        } else {
            false
        };
        Self {
            status: status.as_u16(),
            code: error
                .and_then(RefreshErrorResponse::code)
                .map(str::to_owned),
            error_type: error
                .and_then(RefreshErrorResponse::error_type)
                .map(str::to_owned),
            body: text,
            redacted,
        }
    }

    #[must_use]
    pub const fn redacted(&self) -> bool {
        self.redacted
    }

    #[must_use]
    pub const fn status(&self) -> u16 {
        self.status
    }

    #[must_use]
    pub fn code(&self) -> Option<&str> {
        self.code.as_deref()
    }

    #[must_use]
    pub fn error_type(&self) -> Option<&str> {
        self.error_type.as_deref()
    }

    #[must_use]
    pub fn body(&self) -> &str {
        &self.body
    }
}

impl fmt::Debug for RefreshUpstreamFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RefreshUpstreamFailure")
            .field("status", &self.status)
            .field("code", &self.code.as_ref().map(|_| "<redacted>"))
            .field(
                "error_type",
                &self.error_type.as_ref().map(|_| "<redacted>"),
            )
            .field("body", &"<redacted>")
            .finish()
    }
}

/// 只报告实际触发交换的原因，后台任务按访问令牌的到期时间调度
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RefreshReason {
    Forced,
    ProactiveExpiry,
    UnauthorizedRecovery,
}

/// Codex token 刷新端口
#[async_trait]
pub trait TokenRefresher: Send + Sync + 'static {
    async fn refresh(
        &self,
        refresh_token: &str,
        reason: RefreshReason,
    ) -> Result<TokenPair, RefreshFailure>;
    async fn refresh_with_proxy(
        &self,
        refresh_token: &str,
        reason: RefreshReason,
        proxy: Option<&gateway_core::account::OutboundProxy>,
    ) -> Result<TokenPair, RefreshFailure> {
        if proxy.is_some() {
            return Err(proxy_refresh_failure());
        }
        self.refresh(refresh_token, reason).await
    }

    /// 外层拒绝不属于上游刷新失败，不触发凭据失效或退避
    async fn refresh_for_account(
        &self,
        refresh_token: &str,
        reason: RefreshReason,
        proxy: Option<&gateway_core::account::OutboundProxy>,
        egress: &AccountEgress,
    ) -> Result<Result<TokenPair, RefreshFailure>, gateway_core::error::ProviderError> {
        egress
            .execute(self.refresh_with_proxy(refresh_token, reason, proxy))
            .await
    }
}

fn proxy_refresh_failure() -> RefreshFailure {
    RefreshFailure::RetryableTransport {
        redacted: false,
        source: None,
        message: "account OAuth egress unavailable".to_owned(),
    }
}

/// Authorization Code + PKCE 的一次性 grant
pub struct AuthorizationCodeGrant {
    pub code: SecretString,
    pub code_verifier: SecretString,
}

impl fmt::Debug for AuthorizationCodeGrant {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AuthorizationCodeGrant")
            .field("code", &"[REDACTED]")
            .field("code_verifier", &"[REDACTED]")
            .finish()
    }
}

/// 官方 token endpoint 返回的 token set
///
/// 与官方首次 authorization-code exchange 一致：`id_token`、`access_token` 与
/// `refresh_token` 都是响应的必填字段
/// 这里不检查 token 内容、签名或 claims
pub struct AuthorizationTokenSet {
    pub secret: crate::credential::CodexOAuthSecret,
    pub id_token: SecretString,
    pub scopes: Option<Vec<String>>,
}

impl fmt::Debug for AuthorizationTokenSet {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AuthorizationTokenSet")
            .field("secret", &"[REDACTED]")
            .field("id_token", &"[REDACTED]")
            .finish()
    }
}

/// Authorization Code exchange 的失败分类及受控原因链
#[derive(Debug, Clone, thiserror::Error)]
pub enum AuthorizationCodeExchangeError {
    #[error("authorization code was rejected")]
    Rejected,
    #[error("authorization code exchange is unavailable")]
    Unavailable,
    #[error("authorization code connection failed (request URL redacted)")]
    Connection {
        timed_out: bool,
        #[source]
        source: gateway_core::error::ErrorSource,
    },
    #[error("authorization code exchange send state is ambiguous")]
    Ambiguous {
        #[source]
        source: gateway_core::error::ErrorSource,
    },
}

#[async_trait]
pub trait AuthorizationCodeExchanger: Send + Sync + 'static {
    async fn exchange_authorization_code(
        &self,
        grant: AuthorizationCodeGrant,
    ) -> Result<AuthorizationTokenSet, AuthorizationCodeExchangeError>;
    async fn exchange_with_proxy(
        &self,
        grant: AuthorizationCodeGrant,
        proxy: Option<&gateway_core::account::OutboundProxy>,
    ) -> Result<AuthorizationTokenSet, AuthorizationCodeExchangeError> {
        if proxy.is_some() {
            return Err(AuthorizationCodeExchangeError::Unavailable);
        }
        self.exchange_authorization_code(grant).await
    }
}

/// OpenAI token 续期客户端配置
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenClientConfig {
    /// OpenAI 客户端 ID
    pub client_id: String,
    /// Token 交换入口
    pub token_endpoint: String,
}

/// OpenAI token 续期客户端
#[derive(Clone)]
pub struct OpenAiTokenClient {
    client: Client,
    config: TokenClientConfig,
    profile: CodexWireProfileState,
    runtime_policy: Arc<dyn ProviderRuntimePolicyPort>,
}

/// 官方 Codex token client 无法安全构建
#[derive(Debug, thiserror::Error)]
#[error("official Codex token client could not be built")]
pub struct TokenClientBuildError;

impl OpenAiTokenClient {
    fn with_proxy(
        &self,
        proxy: Option<&gateway_core::account::OutboundProxy>,
    ) -> Result<Self, TokenClientBuildError> {
        let Some(proxy) = proxy else {
            return Ok(self.clone());
        };
        let client = token_http_client(Some(proxy))?;
        Ok(Self {
            client,
            ..self.clone()
        })
    }
    /// 续期和 PAT 验证按执行时的全局配置解析身份
    pub fn new(
        client: Client,
        config: TokenClientConfig,
        profile: CodexWireProfileState,
        runtime_policy: Arc<dyn ProviderRuntimePolicyPort>,
    ) -> Self {
        Self {
            client,
            config,
            profile,
            runtime_policy,
        }
    }

    /// 只用已通过 whoami 验证的 PAT 及响应构造凭据，不混入导入文件中的其他令牌
    pub(crate) async fn verify_personal_access_token(
        &self,
        access_token: &str,
        proxy: Option<&gateway_core::account::OutboundProxy>,
    ) -> Result<(CodexOAuthSecret, CodexOAuthMetadata), PersonalAccessTokenError> {
        if !access_token.starts_with("at-")
            || access_token.len() <= 3
            || access_token.len() > MAX_OAUTH_RESPONSE_BYTES
            || access_token
                .chars()
                .any(|ch| ch.is_whitespace() || ch.is_control())
        {
            return Err(PersonalAccessTokenError::InvalidToken);
        }
        // 复用固定 auth origin 及其 TLS/超时/禁止重定向策略；导入文档不能指定验证地址
        let mut endpoint = reqwest::Url::parse(&self.config.token_endpoint)
            .map_err(|_| PersonalAccessTokenError::Unavailable)?;
        endpoint.set_path(PERSONAL_ACCESS_TOKEN_WHOAMI_PATH);
        endpoint.set_query(None);
        endpoint.set_fragment(None);
        let profile = self
            .profile
            .resolve_global_request_profile(self.runtime_policy.as_ref())
            .await
            .map_err(|_| PersonalAccessTokenError::Unavailable)?;
        let headers = build_codex_profile_headers(&profile)
            .map_err(|_| PersonalAccessTokenError::Unavailable)?;
        let client = self
            .with_proxy(proxy)
            .map_err(|_| PersonalAccessTokenError::Unavailable)?;
        let response = client
            .client
            .get(endpoint)
            .headers(headers)
            .bearer_auth(access_token)
            .send()
            .await
            .map_err(|_| PersonalAccessTokenError::Unavailable)?;
        match response.status() {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                return Err(PersonalAccessTokenError::Rejected);
            }
            status if !status.is_success() => return Err(PersonalAccessTokenError::Unavailable),
            _ => {}
        }
        let (_, body) = read_bounded_response(response)
            .await
            .map_err(|_| PersonalAccessTokenError::InvalidResponse)?;
        let identity: PersonalAccessTokenResponse =
            serde_json::from_slice(&body).map_err(|_| PersonalAccessTokenError::InvalidResponse)?;
        if [
            &identity.chatgpt_user_id,
            &identity.chatgpt_account_id,
            &identity.chatgpt_plan_type,
        ]
        .iter()
        .any(|value| value.trim().is_empty() || value.chars().any(char::is_control))
        {
            return Err(PersonalAccessTokenError::InvalidResponse);
        }
        let metadata = CodexOAuthMetadata {
            email: identity
                .email
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty()),
            chatgpt_user_id: Some(identity.chatgpt_user_id.trim().to_owned()),
            chatgpt_account_id: Some(identity.chatgpt_account_id.trim().to_owned()),
            chatgpt_plan_type: Some(identity.chatgpt_plan_type.trim().to_owned()),
        };
        let secret = CodexOAuthSecret {
            access_token: SecretString::from(access_token),
            refresh_token: None,
            id_token: None,
            pat_fedramp: identity.chatgpt_account_is_fedramp,
        };
        Ok((secret, metadata))
    }
}

/// 构建禁止 redirect 且无自动重试的 Codex token client
///
/// # Errors
///
/// 本地 TLS/HTTP client 初始化失败时返回脱敏错误
pub fn openai_token_client(
    config: TokenClientConfig,
    profile: CodexWireProfileState,
    runtime_policy: Arc<dyn ProviderRuntimePolicyPort>,
) -> Result<OpenAiTokenClient, TokenClientBuildError> {
    let client = token_http_client(None)?;
    Ok(OpenAiTokenClient::new(
        client,
        config,
        profile,
        runtime_policy,
    ))
}

#[derive(Deserialize)]
struct RefreshTokenResponse {
    access_token: Option<String>,
    refresh_token: Option<String>,
    id_token: Option<String>,
}

#[derive(Serialize)]
struct RefreshTokenRequest<'a> {
    client_id: &'a str,
    grant_type: &'static str,
    refresh_token: &'a str,
    refresh_reason: RefreshReason,
}

#[derive(Deserialize)]
struct RefreshErrorResponse {
    error: Option<RefreshError>,
    code: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RefreshError {
    Details(RefreshErrorDetails),
    Code(String),
}

#[derive(Deserialize)]
struct RefreshErrorDetails {
    code: Option<String>,
    message: Option<String>,
    #[serde(rename = "type")]
    error_type: Option<String>,
}

impl RefreshErrorResponse {
    fn code(&self) -> Option<&str> {
        match self.error.as_ref() {
            Some(RefreshError::Details(error)) => error.code.as_deref(),
            Some(RefreshError::Code(code)) => Some(code.as_str()),
            None => None,
        }
        .or(self.code.as_deref())
    }

    fn message(&self) -> Option<String> {
        match self.error.as_ref() {
            Some(RefreshError::Details(error)) => error.message.as_deref(),
            Some(RefreshError::Code(_)) | None => None,
        }
        .map(ToOwned::to_owned)
    }

    fn error_type(&self) -> Option<&str> {
        match self.error.as_ref() {
            Some(RefreshError::Details(error)) => error.error_type.as_deref(),
            Some(RefreshError::Code(_)) | None => None,
        }
    }
}

#[derive(Deserialize)]
struct AuthorizationCodeResponse {
    scope: Option<String>,
    access_token: String,
    refresh_token: String,
    id_token: String,
}

#[async_trait]
impl TokenRefresher for OpenAiTokenClient {
    async fn refresh_with_proxy(
        &self,
        refresh_token: &str,
        reason: RefreshReason,
        proxy: Option<&gateway_core::account::OutboundProxy>,
    ) -> Result<TokenPair, RefreshFailure> {
        let request = self.refresh_request(refresh_token, reason, proxy).await?;
        Self::send_refresh(request, refresh_token).await
    }

    async fn refresh_for_account(
        &self,
        refresh_token: &str,
        reason: RefreshReason,
        proxy: Option<&gateway_core::account::OutboundProxy>,
        egress: &AccountEgress,
    ) -> Result<Result<TokenPair, RefreshFailure>, gateway_core::error::ProviderError> {
        // 解析当前画像期间权限可能变化，完成异步准备后才提交交换
        match self.refresh_request(refresh_token, reason, proxy).await {
            Ok(request) => {
                egress
                    .execute(Self::send_refresh(request, refresh_token))
                    .await
            }
            Err(error) => Ok(Err(error)),
        }
    }

    async fn refresh(
        &self,
        refresh_token: &str,
        reason: RefreshReason,
    ) -> Result<TokenPair, RefreshFailure> {
        self.refresh_with_proxy(refresh_token, reason, None).await
    }
}

impl OpenAiTokenClient {
    async fn refresh_request(
        &self,
        refresh_token: &str,
        reason: RefreshReason,
        proxy: Option<&gateway_core::account::OutboundProxy>,
    ) -> Result<reqwest::RequestBuilder, RefreshFailure> {
        let client =
            self.with_proxy(proxy)
                .map_err(|source| RefreshFailure::RetryableTransport {
                    redacted: false,
                    message: "account OAuth egress unavailable".to_owned(),
                    source: Some(source.into()),
                })?;
        let profile = self
            .profile
            .resolve_global_request_profile(self.runtime_policy.as_ref())
            .await
            .map_err(|source| RefreshFailure::RetryableTransport {
                redacted: false,
                source: Some(source),
                message: "OpenAI OAuth refresh profile is unavailable".to_owned(),
            })?;
        let headers =
            build_codex_profile_headers(&profile).map_err(|source| RefreshFailure::Transport {
                redacted: false,
                source: Some(source.into()),
                message: Some("OpenAI OAuth refresh profile is invalid".to_owned()),
                upstream: None,
            })?;
        Ok(client
            .client
            .post(&self.config.token_endpoint)
            .headers(headers)
            .json(&RefreshTokenRequest {
                client_id: self.config.client_id.as_str(),
                grant_type: "refresh_token",
                refresh_token,
                refresh_reason: reason,
            }))
    }

    async fn send_refresh(
        request: reqwest::RequestBuilder,
        refresh_token: &str,
    ) -> Result<TokenPair, RefreshFailure> {
        let response = request.send().await.map_err(refresh_transport_failure)?;
        let (status, body) = read_bounded_response(response).await?;
        if !status.is_success() {
            let mut failure = classify_refresh_failure(status, &body);
            failure.redact_refresh_token(refresh_token);
            return Err(failure);
        }
        parse_token_pair(&body).map_err(|source| RefreshFailure::Transport {
            redacted: true,
            source: Some(source),
            message: Some("OpenAI OAuth refresh returned an invalid success response".to_owned()),
            upstream: None,
        })
    }
}

#[async_trait]
impl AuthorizationCodeExchanger for OpenAiTokenClient {
    async fn exchange_with_proxy(
        &self,
        grant: AuthorizationCodeGrant,
        proxy: Option<&gateway_core::account::OutboundProxy>,
    ) -> Result<AuthorizationTokenSet, AuthorizationCodeExchangeError> {
        self.with_proxy(proxy)
            .map_err(|_| AuthorizationCodeExchangeError::Unavailable)?
            .exchange_authorization_code(grant)
            .await
    }
    async fn exchange_authorization_code(
        &self,
        grant: AuthorizationCodeGrant,
    ) -> Result<AuthorizationTokenSet, AuthorizationCodeExchangeError> {
        // 与官方登录流程一致，PKCE 表单使用基础 HTTP 客户端，不注入 Core 身份头
        let response = self
            .client
            .post(&self.config.token_endpoint)
            .form(&[
                ("grant_type", "authorization_code"),
                ("client_id", self.config.client_id.as_str()),
                ("code", grant.code.expose_secret()),
                ("redirect_uri", OFFICIAL_CODEX_REDIRECT_URI),
                ("code_verifier", grant.code_verifier.expose_secret()),
            ])
            .send()
            .await
            .map_err(|error| {
                // 连接阶段包含代理隧道和 TLS 握手，此时授权码尚未发往上游
                if error.is_connect() {
                    AuthorizationCodeExchangeError::Connection {
                        timed_out: error.is_timeout(),
                        source: error.without_url().into(),
                    }
                } else {
                    AuthorizationCodeExchangeError::Ambiguous {
                        source: error.without_url().into(),
                    }
                }
            })?;
        let (status, body) = read_bounded_response(response).await.map_err(|error| {
            AuthorizationCodeExchangeError::Ambiguous {
                source: error.into(),
            }
        })?;
        if !status.is_success() {
            return Err(match status.as_u16() {
                429 | 500..=599 => AuthorizationCodeExchangeError::Unavailable,
                _ => AuthorizationCodeExchangeError::Rejected,
            });
        }
        let tokens = serde_json::from_slice::<AuthorizationCodeResponse>(&body)
            .map_err(|_| AuthorizationCodeExchangeError::Rejected)?;
        let id_token = SecretString::from(tokens.id_token);
        Ok(AuthorizationTokenSet {
            secret: CodexOAuthSecret {
                pat_fedramp: false,
                access_token: SecretString::from(tokens.access_token),
                refresh_token: Some(SecretString::from(tokens.refresh_token)),
                id_token: None,
            },
            id_token,
            // 仅记录上游确认的范围，不能把请求范围当成授权结果
            scopes: tokens
                .scope
                .map(|scope| scope.split_ascii_whitespace().map(str::to_owned).collect()),
        })
    }
}

fn token_http_client(
    proxy: Option<&gateway_core::account::OutboundProxy>,
) -> Result<Client, TokenClientBuildError> {
    ensure_rustls_provider();
    let builder = gateway_egress::http_client(proxy)
        .map_err(|_| TokenClientBuildError)?
        .redirect(Policy::none())
        .connect_timeout(TOKEN_CONNECT_TIMEOUT)
        .timeout(TOKEN_REQUEST_TIMEOUT);
    build_reqwest_client_with_custom_ca(builder).map_err(|_| TokenClientBuildError)
}

async fn read_bounded_response(
    mut response: reqwest::Response,
) -> Result<(StatusCode, Vec<u8>), RefreshFailure> {
    let status = response.status();
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| RefreshFailure::Transport {
            redacted: error.url().is_some(),
            message: Some("OpenAI OAuth response body read failed".to_owned()),
            upstream: None,
            source: Some(error.without_url().into()),
        })?
    {
        let next_len = body
            .len()
            .checked_add(chunk.len())
            .filter(|length| *length <= MAX_OAUTH_RESPONSE_BYTES)
            .ok_or_else(|| RefreshFailure::Transport {
                message: Some(format!(
                    "OpenAI OAuth response exceeded {MAX_OAUTH_RESPONSE_BYTES} bytes"
                )),
                upstream: None,
                source: None,
                redacted: true,
            })?;
        body.reserve(next_len.saturating_sub(body.len()));
        body.extend_from_slice(&chunk);
    }
    Ok((status, body))
}

#[derive(Debug, thiserror::Error)]
#[error("OpenAI OAuth ID token claims are invalid")]
struct InvalidRefreshClaims;

fn parse_token_pair(body: &[u8]) -> Result<TokenPair, gateway_core::error::ErrorSource> {
    let tokens = serde_json::from_slice::<RefreshTokenResponse>(body)
        .map_err(gateway_core::error::ErrorSource::new)?;
    if tokens
        .id_token
        .as_deref()
        .is_some_and(|token| super::types::parse_chatgpt_jwt_claims(token).is_err())
    {
        return Err(InvalidRefreshClaims.into());
    }
    Ok(TokenPair {
        access_token: tokens.access_token,
        // OAuth 刷新响应可能省略未变更的 RT；缺失时由调用方保留当前值
        refresh_token: tokens.refresh_token,
        // 官方刷新响应允许省略 ID token；缺失时由调用方保留当前值
        id_token: tokens.id_token,
    })
}

fn classify_refresh_failure(status: StatusCode, body: &[u8]) -> RefreshFailure {
    // 官方刷新错误的消息与错误码分别位于 `error.message`、`error.code`；
    // `error` 字符串与顶层 `code` 仅用于兼容官方客户端自身的错误码提取契约
    let error = serde_json::from_slice::<RefreshErrorResponse>(body).ok();
    let message = error.as_ref().and_then(RefreshErrorResponse::message);
    let upstream = || {
        Some(Box::new(RefreshUpstreamFailure::new(
            status,
            body,
            error.as_ref(),
        )))
    };
    let normalized_code = error
        .as_ref()
        .and_then(RefreshErrorResponse::code)
        .map(str::to_ascii_lowercase);
    if matches!(
        normalized_code.as_deref(),
        Some("refresh_token_expired" | "refresh_token_reused" | "refresh_token_invalidated")
    ) {
        return RefreshFailure::InvalidGrant {
            message,
            upstream: upstream(),
        };
    }
    // 其余 401 保留有界退避，避免仅凭授权失败文案将账号误判为停用
    if status != StatusCode::UNAUTHORIZED
        && message.as_deref().is_some_and(|message| {
            message
                .to_ascii_lowercase()
                .contains("account has been deactivated")
        })
    {
        return RefreshFailure::Banned {
            message,
            upstream: upstream(),
        };
    }
    RefreshFailure::Transport {
        redacted: false,
        source: None,
        message,
        upstream: upstream(),
    }
}

fn refresh_transport_failure(error: reqwest::Error) -> RefreshFailure {
    let retryable = is_safe_to_retry_refresh_transport(&error);
    let redacted = error.url().is_some();
    let source = Some(error.without_url().into());
    let message = "OpenAI OAuth transport failed".to_owned();
    if retryable {
        RefreshFailure::RetryableTransport {
            message,
            source,
            redacted,
        }
    } else {
        RefreshFailure::Transport {
            message: Some(message),
            upstream: None,
            source,
            redacted,
        }
    }
}

fn is_safe_to_retry_refresh_transport(error: &reqwest::Error) -> bool {
    let message = error.to_string().to_ascii_lowercase();
    message.contains("econnrefused")
        || message.contains("could not resolve proxy")
        || message.contains("could not resolve host")
        || message.contains("curl exited with code 5")
        || message.contains("curl exited with code 6")
        || message.contains("curl exited with code 7")
        || message.contains("curl exited with code 35")
        || message.contains("dns error")
        || message.contains("connection refused")
        || message.contains("network is unreachable")
        || message.contains("tls handshake")
}

fn redact_oauth_tokens(value: &mut serde_json::Value) -> bool {
    let mut redacted = false;
    match value {
        serde_json::Value::Object(fields) => {
            for (key, value) in fields {
                let sensitive = [
                    "access_token",
                    "refresh_token",
                    "id_token",
                    "client_secret",
                    "authorization",
                    "cookie",
                ]
                .iter()
                .any(|field| key.eq_ignore_ascii_case(field));
                if sensitive && !value.is_null() {
                    *value = serde_json::Value::String("[REDACTED]".to_owned());
                    redacted = true;
                } else {
                    redacted |= redact_oauth_tokens(value);
                }
            }
        }
        serde_json::Value::Array(values) => {
            for value in values {
                redacted |= redact_oauth_tokens(value);
            }
        }
        _ => {}
    }
    redacted
}
