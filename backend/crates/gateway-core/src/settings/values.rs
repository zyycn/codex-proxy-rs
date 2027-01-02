//! 请求可覆盖的运行设置值，以及共享配置的不可变构造接口

use std::{collections::BTreeMap, sync::Arc};

use crate::identity::ProviderKind;

/// Provider 明确支持的过载等待超限处理方式
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverloadWaitAction {
    ReturnError,
    SwitchAccount,
    RetrySameAccount,
}

impl OverloadWaitAction {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReturnError => "return_error",
            Self::SwitchAccount => "switch_account",
            Self::RetrySameAccount => "retry_same_account",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "return_error" => Some(Self::ReturnError),
            "switch_account" => Some(Self::SwitchAccount),
            "retry_same_account" => Some(Self::RetrySameAccount),
            _ => None,
        }
    }
}

/// 请求可覆盖的运行设置事实；编译产物不能反向改写本值
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingsValues {
    #[serde(default)]
    pub(crate) prompt_rewrite_rules: Arc<[super::prompt_rewrite::PromptRewriteRule]>,
    #[serde(default)]
    pub(crate) session_error_protection: crate::account::SessionErrorProtection,
    #[serde(skip, default = "initial_protection_revision")]
    pub(crate) session_error_protection_revision: u64,
    #[serde(default)]
    pub(crate) account_error_protection: crate::account::AccountErrorProtection,
    #[serde(skip, default = "initial_protection_revision")]
    pub(crate) account_error_protection_revision: u64,
    pub(crate) pricing: Arc<crate::metering::PricingOverrides>,
    pub(crate) request_profiles: Arc<BTreeMap<ProviderKind, crate::account::OpaqueProviderData>>,
    pub(crate) codex_privacy_policy: super::privacy::CodexPrivacyPolicy,
    pub(crate) request_location_enabled: bool,
    pub(crate) request_location: crate::account::RequestLocation,
    pub(crate) max_concurrent_per_account: u32,
    pub(crate) max_rpm_per_account: u32,
    pub(crate) max_waiting_per_key: u32,
    pub(crate) max_waiting_per_account: u32,
    pub(crate) key_queue_timeout_seconds: u32,
    pub(crate) account_queue_timeout_seconds: u32,
    pub(crate) switch_account_on_queue_failure: bool,
    pub(crate) max_same_account_retries: u32,
    pub(crate) max_retry_after_seconds: u32,
    pub(crate) overload_wait_action: OverloadWaitAction,
    pub(crate) overload_retry_delays_seconds: Arc<[u32]>,
    pub(crate) openai_guardian_reserved_concurrency: u32,
    pub(crate) openai_websocket_pool: crate::settings::OpenAiWebSocketPoolSettings,
    pub(crate) openai_request_settings: crate::settings::OpenAiRequestSettings,
    pub(crate) account_affinity: crate::account::AccountAffinity,
    pub(crate) migrate_session_on_account_loss: bool,
    pub(crate) max_account_rotations: u32,
    pub(crate) session_affinity_ttl_hours: u32,
    pub(crate) responses_max_decompressed_body_bytes: u64,
    pub(crate) smart_scheduling: crate::account::SmartSchedulingConfig,
    #[serde(default)]
    pub(crate) quota_reset_window_weights: crate::account::QuotaResetConfig,
    pub(crate) rotation_strategy: String,
    pub(crate) model_mappings: Arc<BTreeMap<String, String>>,
    pub(crate) require_codex_client: bool,
    pub(crate) min_codex_desktop_version: Option<String>,
    pub(crate) min_codex_cli_version: Option<String>,
}

fn initial_protection_revision() -> u64 {
    1
}

impl SettingsValues {
    #[must_use]
    pub fn with_prompt_rewrite_rules(
        mut self,
        rules: Vec<super::prompt_rewrite::PromptRewriteRule>,
    ) -> Self {
        self.prompt_rewrite_rules = rules.into();
        self
    }

    #[must_use]
    pub fn with_session_error_protection(
        mut self,
        policy: crate::account::SessionErrorProtection,
        revision: u64,
    ) -> Self {
        self.session_error_protection = policy;
        self.session_error_protection_revision = revision;
        self
    }

    #[must_use]
    pub const fn with_account_error_protection_revision(mut self, revision: u64) -> Self {
        self.account_error_protection_revision = revision;
        self
    }

    #[must_use]
    pub const fn account_error_protection_revision(&self) -> u64 {
        self.account_error_protection_revision
    }

    #[must_use]
    pub fn with_account_error_protection(
        mut self,
        policy: crate::account::AccountErrorProtection,
    ) -> Self {
        self.account_error_protection = policy;
        self
    }

    #[must_use]
    pub const fn account_error_protection(&self) -> &crate::account::AccountErrorProtection {
        &self.account_error_protection
    }

    #[must_use]
    pub fn with_codex_privacy_policy(mut self, policy: super::privacy::CodexPrivacyPolicy) -> Self {
        self.codex_privacy_policy = policy;
        self
    }

    #[must_use]
    pub const fn with_session_affinity_ttl_hours(mut self, hours: u32) -> Self {
        self.session_affinity_ttl_hours = hours;
        self
    }

    #[must_use]
    pub const fn with_account_affinity(
        mut self,
        affinity: crate::account::AccountAffinity,
    ) -> Self {
        self.account_affinity = affinity;
        self
    }

    #[must_use]
    pub const fn with_migrate_session_on_account_loss(mut self, enabled: bool) -> Self {
        self.migrate_session_on_account_loss = enabled;
        self
    }

    #[must_use]
    pub const fn with_max_same_account_retries(mut self, retries: u32) -> Self {
        self.max_same_account_retries = retries;
        self
    }

    #[must_use]
    pub fn with_overload_retry(
        mut self,
        action: OverloadWaitAction,
        delays_seconds: Vec<u32>,
    ) -> Self {
        self.overload_wait_action = action;
        self.overload_retry_delays_seconds = delays_seconds.into();
        self
    }

    /// 网关接受的单次服务器建议等待上限
    #[must_use]
    pub const fn with_max_retry_after_seconds(mut self, seconds: u32) -> Self {
        self.max_retry_after_seconds = seconds;
        self
    }

    #[must_use]
    pub const fn with_max_account_rotations(mut self, rotations: u32) -> Self {
        self.max_account_rotations = rotations;
        self
    }

    #[must_use]
    pub const fn with_max_rpm_per_account(mut self, limit: u32) -> Self {
        self.max_rpm_per_account = limit;
        self
    }

    #[must_use]
    pub const fn with_openai_guardian_reserved_concurrency(mut self, reserved: u32) -> Self {
        self.openai_guardian_reserved_concurrency = reserved;
        self
    }

    #[must_use]
    pub fn with_openai_websocket_pool(
        mut self,
        settings: crate::settings::OpenAiWebSocketPoolSettings,
    ) -> Self {
        self.openai_websocket_pool = settings;
        self
    }

    #[must_use]
    pub fn with_openai_request_settings(
        mut self,
        settings: crate::settings::OpenAiRequestSettings,
    ) -> Self {
        self.openai_request_settings = settings;
        self
    }

    #[must_use]
    pub const fn openai_websocket_pool(&self) -> &crate::settings::OpenAiWebSocketPoolSettings {
        &self.openai_websocket_pool
    }

    #[must_use]
    pub const fn openai_request_settings(&self) -> &crate::settings::OpenAiRequestSettings {
        &self.openai_request_settings
    }

    #[must_use]
    pub fn request_profiles(&self) -> &BTreeMap<ProviderKind, crate::account::OpaqueProviderData> {
        &self.request_profiles
    }

    #[must_use]
    pub const fn with_quota_reset_window_weights(
        mut self,
        weights: crate::account::QuotaResetConfig,
    ) -> Self {
        self.quota_reset_window_weights = weights;
        self
    }

    #[must_use]
    pub const fn with_smart_scheduling(
        mut self,
        config: crate::account::SmartSchedulingConfig,
    ) -> Self {
        self.smart_scheduling = config;
        self
    }

    #[must_use]
    pub fn with_pricing(
        mut self,
        pricing: impl Into<Arc<crate::metering::PricingOverrides>>,
    ) -> Self {
        self.pricing = pricing.into();
        self
    }

    #[must_use]
    pub fn with_request_profiles(
        mut self,
        profiles: BTreeMap<ProviderKind, crate::account::OpaqueProviderData>,
    ) -> Self {
        self.request_profiles = Arc::new(profiles);
        self
    }

    #[must_use]
    pub const fn with_responses_max_decompressed_body_bytes(mut self, bytes: u64) -> Self {
        self.responses_max_decompressed_body_bytes = bytes;
        self
    }

    #[must_use]
    pub fn with_request_location(
        mut self,
        location: crate::account::RequestLocation,
        enabled: bool,
    ) -> Self {
        self.request_location_enabled = enabled;
        self.request_location = location;
        self
    }

    #[must_use]
    pub const fn with_concurrency_queues(
        mut self,
        max_waiting_per_key: u32,
        max_waiting_per_account: u32,
        key_timeout_seconds: u32,
        account_timeout_seconds: u32,
        switch_on_failure: bool,
    ) -> Self {
        self.max_waiting_per_key = max_waiting_per_key;
        self.max_waiting_per_account = max_waiting_per_account;
        self.key_queue_timeout_seconds = key_timeout_seconds;
        self.account_queue_timeout_seconds = account_timeout_seconds;
        self.switch_account_on_queue_failure = switch_on_failure;
        self
    }

    #[must_use]
    pub fn new(
        max_concurrent_per_account: u32,
        rotation_strategy: impl Into<String>,
        model_mappings: BTreeMap<String, String>,
        min_codex_desktop_version: Option<String>,
        min_codex_cli_version: Option<String>,
    ) -> Self {
        Self {
            prompt_rewrite_rules: Default::default(),
            session_error_protection: Default::default(),
            session_error_protection_revision: 1,
            account_error_protection: Default::default(),
            account_error_protection_revision: 1,
            request_profiles: Arc::default(),
            pricing: Arc::default(),
            codex_privacy_policy: Default::default(),
            request_location_enabled: false,
            request_location: crate::account::RequestLocation::default(),
            max_concurrent_per_account,
            max_rpm_per_account: 0,
            max_waiting_per_key: 0,
            max_waiting_per_account: 0,
            key_queue_timeout_seconds: 30,
            account_queue_timeout_seconds: 30,
            switch_account_on_queue_failure: false,
            max_same_account_retries: 3,
            max_retry_after_seconds: 240,
            overload_wait_action: OverloadWaitAction::SwitchAccount,
            overload_retry_delays_seconds: Arc::from([30, 60, 120]),
            openai_guardian_reserved_concurrency: 0,
            openai_websocket_pool: Default::default(),
            openai_request_settings: Default::default(),
            account_affinity: crate::account::AccountAffinity::default(),
            migrate_session_on_account_loss: true,
            max_account_rotations: 3,
            session_affinity_ttl_hours: 24,
            responses_max_decompressed_body_bytes: 64 * 1024 * 1024,
            smart_scheduling: crate::account::SmartSchedulingConfig::default(),
            quota_reset_window_weights: crate::account::QuotaResetConfig::default(),
            rotation_strategy: rotation_strategy.into(),
            model_mappings: Arc::new(model_mappings),
            require_codex_client: false,
            min_codex_desktop_version,
            min_codex_cli_version,
        }
    }

    #[must_use]
    pub fn with_model_mappings(mut self, mappings: BTreeMap<String, String>) -> Self {
        self.model_mappings = Arc::new(mappings);
        self
    }

    #[must_use]
    pub const fn with_require_codex_client(mut self, required: bool) -> Self {
        self.require_codex_client = required;
        self
    }

    #[must_use]
    pub const fn require_codex_client(&self) -> bool {
        self.require_codex_client
    }

    #[must_use]
    pub fn with_min_codex_client_versions(
        mut self,
        versions: crate::policy::CodexClientMinVersions,
    ) -> Self {
        self.min_codex_desktop_version = versions.desktop().map(ToString::to_string);
        self.min_codex_cli_version = versions.cli().map(ToString::to_string);
        self
    }
}

/// 请求排队、重试和账号选择的数值约束，返回不合法的设置字段
pub fn validate_request_limits(
    max_waiting_per_key: u32,
    max_waiting_per_account: u32,
    key_timeout_seconds: u32,
    account_timeout_seconds: u32,
    max_same_account_retries: u32,
    max_account_rotations: u32,
    affinity_ttl_hours: u32,
) -> Result<(), &'static str> {
    for (valid, field) in [
        (max_waiting_per_key <= 1_000, "max_waiting_per_key"),
        (max_waiting_per_account <= 1_000, "max_waiting_per_account"),
        (
            (1..=120).contains(&key_timeout_seconds),
            "key_queue_timeout_seconds",
        ),
        (
            (1..=120).contains(&account_timeout_seconds),
            "account_queue_timeout_seconds",
        ),
        (
            max_same_account_retries < super::MAX_REQUEST_ATTEMPTS,
            "max_same_account_retries",
        ),
        (
            max_account_rotations < super::MAX_REQUEST_ATTEMPTS,
            "max_account_rotations",
        ),
        (
            (1..=crate::account::MAX_SESSION_AFFINITY_TTL_HOURS).contains(&affinity_ttl_hours),
            "session_affinity_ttl_hours",
        ),
    ] {
        if !valid {
            return Err(field);
        }
    }
    Ok(())
}

/// 解压上限必须能作为非零缓冲区长度使用
pub fn response_body_limit(bytes: u64) -> Result<std::num::NonZeroUsize, &'static str> {
    isize::try_from(bytes)
        .ok()
        .and_then(|bytes| usize::try_from(bytes).ok())
        .and_then(std::num::NonZeroUsize::new)
        .ok_or("responses_max_decompressed_body_bytes")
}

/// 管理写入与请求覆盖共用客户端最低版本解析
pub fn client_min_versions(
    desktop: Option<&str>,
    cli: Option<&str>,
) -> Result<crate::policy::CodexClientMinVersions, &'static str> {
    use crate::policy::{CodexClientMinVersions, CodexClientVersion};
    Ok(CodexClientMinVersions::new(
        desktop
            .map(CodexClientVersion::parse)
            .transpose()
            .map_err(|_| "min_codex_desktop_version")?,
        cli.map(CodexClientVersion::parse)
            .transpose()
            .map_err(|_| "min_codex_cli_version")?,
    ))
}
