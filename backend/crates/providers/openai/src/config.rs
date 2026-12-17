//! OpenAI Provider 启动配置；客户端身份由管理端设置持久化

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use url::Url;

use crate::credential::CodexQuotaRefreshPolicy;
use crate::transport::session::{CodexSessionIdentity, CodexSessionIdentityError};
use crate::{
    OFFICIAL_CODEX_BASE_URL,
    credential::token_client::{
        OFFICIAL_CODEX_OAUTH_CLIENT_ID, OFFICIAL_CODEX_TOKEN_ENDPOINT, TokenClientConfig,
    },
};

/// 本服务的流式请求默认重试次数
pub const DEFAULT_STREAM_MAX_RETRIES: u64 = 5;
/// 防止错误配置产生无界隐藏重放；与官方 Codex 的硬上限一致
pub const MAX_STREAM_MAX_RETRIES: u64 = 100;
/// 容量拒绝回退本地退避的默认起始等待秒数
pub const DEFAULT_CAPACITY_RETRY_INITIAL_DELAY_SECONDS: u64 = 3;
/// 容量拒绝回退本地退避的默认单次基准上限秒数
pub const DEFAULT_CAPACITY_RETRY_MAX_DELAY_SECONDS: u64 = 12;
/// 防止错误配置产生过长单次本地等待的硬上限秒数
pub const MAX_CAPACITY_RETRY_DELAY_SECONDS: u64 = 60;

const fn default_stream_max_retries() -> u64 {
    DEFAULT_STREAM_MAX_RETRIES
}

const fn default_capacity_retry_initial_delay_seconds() -> u64 {
    DEFAULT_CAPACITY_RETRY_INITIAL_DELAY_SECONDS
}

const fn default_capacity_retry_max_delay_seconds() -> u64 {
    DEFAULT_CAPACITY_RETRY_MAX_DELAY_SECONDS
}

/// OpenAI Provider 唯一启动配置
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct OpenAiConfig {
    #[serde(skip)]
    pub(crate) timezone: gateway_core::time::DeploymentTimeZone,
    #[serde(default)]
    pub api: CodexApiConfig,
    #[serde(default)]
    pub quota: CodexQuotaSettings,
    #[serde(default)]
    pub auth: CodexAuthSettings,
    #[serde(default)]
    pub capacity_retry: CodexCapacityRetrySettings,
    #[serde(default = "default_stream_max_retries")]
    pub stream_max_retries: u64,
    #[serde(skip)]
    identity_secret_path: PathBuf,
}

impl OpenAiConfig {
    #[must_use]
    pub fn with_timezone(mut self, timezone: gateway_core::time::DeploymentTimeZone) -> Self {
        self.timezone = timezone;
        self
    }

    /// 校验 Provider-owned 字段，并从统一运行数据目录定位会话身份密钥
    pub fn resolve_and_validate(
        &mut self,
        runtime_data_dir: &Path,
    ) -> Result<(), OpenAiConfigError> {
        self.api.validate()?;
        self.quota.validate()?;
        self.auth.validate()?;
        self.capacity_retry.validate()?;
        self.identity_secret_path = runtime_data_dir.join("identity_hmac_secret");
        Ok(())
    }

    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.api.base_url
    }

    #[must_use]
    pub fn quota_refresh_policy(&self) -> CodexQuotaRefreshPolicy {
        self.quota.refresh_policy()
    }

    #[must_use]
    pub fn token_client_config(&self) -> TokenClientConfig {
        TokenClientConfig {
            client_id: self.auth.oauth_client_id.clone(),
            token_endpoint: self.auth.oauth_token_endpoint.clone(),
        }
    }

    #[must_use]
    pub fn oauth_client_id(&self) -> &str {
        &self.auth.oauth_client_id
    }

    #[must_use]
    pub const fn oauth_refresh_enabled(&self) -> bool {
        self.auth.refresh_enabled
    }

    /// 返回经官方同款硬上限约束后的上游流重试预算
    #[must_use]
    pub fn stream_max_retries(&self) -> u32 {
        u32::try_from(self.stream_max_retries.min(MAX_STREAM_MAX_RETRIES))
            .unwrap_or(MAX_STREAM_MAX_RETRIES as u32)
    }

    #[must_use]
    pub const fn capacity_retry(&self) -> CodexCapacityRetrySettings {
        self.capacity_retry
    }

    pub(crate) fn session_identity(
        &self,
    ) -> Result<CodexSessionIdentity, CodexSessionIdentityError> {
        CodexSessionIdentity::load_or_create(&self.identity_secret_path)
    }
}

impl Default for OpenAiConfig {
    fn default() -> Self {
        Self {
            timezone: Default::default(),
            api: CodexApiConfig::default(),
            quota: CodexQuotaSettings::default(),
            auth: CodexAuthSettings::default(),
            capacity_retry: CodexCapacityRetrySettings::default(),
            stream_max_retries: DEFAULT_STREAM_MAX_RETRIES,
            identity_secret_path: PathBuf::new(),
        }
    }
}

/// Codex 上游 API 的 Provider-owned 地址配置
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct CodexApiConfig {
    pub base_url: String,
}

impl Default for CodexApiConfig {
    fn default() -> Self {
        Self {
            base_url: OFFICIAL_CODEX_BASE_URL.to_owned(),
        }
    }
}

impl CodexApiConfig {
    fn validate(&self) -> Result<(), OpenAiConfigError> {
        let url = crate::transport::parse_upstream_base_url(&self.base_url)
            .ok_or(OpenAiConfigError::InvalidField("openai.api.base_url"))?;
        // OAuth 启动地址的 HTTP 例外仅用于本机联调，不沿用 API Key 中转账号的传输选择
        let loopback = match url.host() {
            Some(url::Host::Domain("localhost")) => true,
            Some(url::Host::Ipv4(address)) => address.is_loopback(),
            Some(url::Host::Ipv6(address)) => address.is_loopback(),
            _ => false,
        };
        if url.scheme() == "http" && !loopback {
            return Err(OpenAiConfigError::InvalidField("openai.api.base_url"));
        }
        Ok(())
    }
}

/// OpenAI Provider 的额度刷新策略
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct CodexQuotaSettings {
    /// 保留模型目录的刷新周期；额度独立每 30 秒检查周期复核和 reset 到期条件
    pub refresh_interval_minutes: u64,
}

impl Default for CodexQuotaSettings {
    fn default() -> Self {
        Self {
            refresh_interval_minutes: 15,
        }
    }
}

impl CodexQuotaSettings {
    fn validate(&self) -> Result<(), OpenAiConfigError> {
        if self.refresh_interval_minutes == 0 {
            return Err(OpenAiConfigError::InvalidField(
                "openai.quota.refresh_interval_minutes",
            ));
        }
        Ok(())
    }

    fn refresh_policy(&self) -> CodexQuotaRefreshPolicy {
        CodexQuotaRefreshPolicy::new(Duration::from_secs(
            self.refresh_interval_minutes.saturating_mul(60),
        ))
    }
}

/// OpenAI OAuth 的 Provider-owned 运行开关和端点
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct CodexAuthSettings {
    pub refresh_enabled: bool,
    pub oauth_client_id: String,
    pub oauth_token_endpoint: String,
}

impl Default for CodexAuthSettings {
    fn default() -> Self {
        Self {
            refresh_enabled: true,
            oauth_client_id: OFFICIAL_CODEX_OAUTH_CLIENT_ID.to_owned(),
            oauth_token_endpoint: OFFICIAL_CODEX_TOKEN_ENDPOINT.to_owned(),
        }
    }
}

impl CodexAuthSettings {
    fn validate(&self) -> Result<(), OpenAiConfigError> {
        if self.oauth_client_id.trim().is_empty()
            || Url::parse(&self.oauth_token_endpoint)
                .ok()
                .filter(|url| matches!(url.scheme(), "http" | "https") && url.host_str().is_some())
                .is_none()
        {
            return Err(OpenAiConfigError::InvalidField("openai.auth"));
        }
        Ok(())
    }
}

/// 上游容量拒绝超过 `max_retry_after_seconds` 时的同账号本地退避策略
///
/// 默认关闭，保持严格遵守上游 Retry-After 的官方语义
/// 启用后仅在未收到 `NO_MORE_RETRY` 时按本地指数退避重试原账号
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct CodexCapacityRetrySettings {
    /// 上游容量拒绝的 Retry-After 超限时，是否回退为本地退避继续同账号重试
    pub fallback_to_local_backoff: bool,
    /// 回退本地指数退避的起始间隔秒数
    #[serde(default = "default_capacity_retry_initial_delay_seconds")]
    pub initial_delay_seconds: u64,
    /// 回退本地指数退避的单次基准上限秒数，不含附加抖动
    #[serde(default = "default_capacity_retry_max_delay_seconds")]
    pub max_delay_seconds: u64,
}

impl Default for CodexCapacityRetrySettings {
    fn default() -> Self {
        Self {
            fallback_to_local_backoff: false,
            initial_delay_seconds: DEFAULT_CAPACITY_RETRY_INITIAL_DELAY_SECONDS,
            max_delay_seconds: DEFAULT_CAPACITY_RETRY_MAX_DELAY_SECONDS,
        }
    }
}

impl CodexCapacityRetrySettings {
    fn validate(&self) -> Result<(), OpenAiConfigError> {
        if self.initial_delay_seconds == 0
            || self.initial_delay_seconds > MAX_CAPACITY_RETRY_DELAY_SECONDS
        {
            return Err(OpenAiConfigError::InvalidField(
                "openai.capacity_retry.initial_delay_seconds",
            ));
        }
        if self.max_delay_seconds < self.initial_delay_seconds
            || self.max_delay_seconds > MAX_CAPACITY_RETRY_DELAY_SECONDS
        {
            return Err(OpenAiConfigError::InvalidField(
                "openai.capacity_retry.max_delay_seconds",
            ));
        }
        Ok(())
    }

    #[must_use]
    pub const fn initial_delay(self) -> Duration {
        Duration::from_secs(self.initial_delay_seconds)
    }

    #[must_use]
    pub const fn max_delay(self) -> Duration {
        Duration::from_secs(self.max_delay_seconds)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OpenAiConfigError {
    #[error("OpenAI configuration field is invalid: {0}")]
    InvalidField(&'static str),
}
