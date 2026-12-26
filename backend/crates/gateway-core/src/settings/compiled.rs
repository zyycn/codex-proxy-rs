//! 将运行设置校验并编译为账号选择、并发排队与请求限制策略

use std::time::Duration;

use super::{InvalidSettings, SettingsValues};
use crate::{
    account::{AccountConcurrency, AccountSelectionPolicy, RotationStrategy},
    concurrency::ConcurrencyQueuePolicy,
    policy::CodexClientMinVersions,
};

// 持久快照和请求覆盖共用同一编译结果，避免参数校验与派生规则分叉
#[derive(Debug, Clone)]
pub(crate) struct CompiledSettings {
    pub(crate) values: SettingsValues,
    pub(crate) prompt_rewrite: std::sync::Arc<super::prompt_rewrite::CompiledPromptRewrite>,
    pub(crate) session_error_protection:
        Option<std::sync::Arc<crate::account::CompiledProtectionRules>>,
    pub(crate) account_error_protection:
        std::sync::Arc<crate::account::CompiledAccountErrorProtection>,
    pub(crate) privacy: Option<std::sync::Arc<dyn super::privacy::CompiledPrivacyPolicy>>,
    pub(crate) account_selection_policy: AccountSelectionPolicy,
    pub(crate) client_queue_policy: ConcurrencyQueuePolicy,
    pub(crate) responses_max_decompressed_body_bytes: std::num::NonZeroUsize,
    pub(crate) min_codex_client_versions: CodexClientMinVersions,
    pub(crate) request_location: Option<crate::account::RequestLocation>,
}

impl CompiledSettings {
    pub(crate) fn new(
        mut settings: SettingsValues,
        compiler: Option<&dyn super::privacy::PrivacyPolicyCompiler>,
        previous: Option<&Self>,
    ) -> Result<Self, InvalidSettings> {
        if let Some(previous) = previous {
            settings.session_error_protection_revision =
                previous.values.session_error_protection_revision;
            settings.account_error_protection_revision =
                previous.values.account_error_protection_revision;
        }
        if settings.account_error_protection_revision == 0
            || settings.session_error_protection_revision == 0
        {
            return Err(InvalidSettings);
        }
        settings
            .account_error_protection
            .validate()
            .map_err(|_| InvalidSettings)?;
        let prompt_rewrite = previous
            .filter(|prior| prior.values.prompt_rewrite_rules == settings.prompt_rewrite_rules)
            .map_or_else(
                || {
                    super::prompt_rewrite::CompiledPromptRewrite::new(std::sync::Arc::clone(
                        &settings.prompt_rewrite_rules,
                    ))
                    .map(std::sync::Arc::new)
                    .map_err(|_| InvalidSettings)
                },
                |prior| Ok(prior.prompt_rewrite.clone()),
            )?;
        let session = &settings.session_error_protection;
        session.validate().map_err(|_| InvalidSettings)?;
        let session_error_protection = session.enabled.then(|| {
            previous
                .filter(|prior| prior.values.session_error_protection.rules == session.rules)
                .and_then(|prior| prior.session_error_protection.clone())
                .unwrap_or_else(|| {
                    std::sync::Arc::new(crate::account::CompiledProtectionRules::new(
                        &session.rules,
                    ))
                })
        });
        let account_error_protection = previous
            .filter(|previous| {
                previous.values.account_error_protection == settings.account_error_protection
            })
            .map_or_else(
                || std::sync::Arc::new(settings.account_error_protection.compile()),
                |previous| previous.account_error_protection.clone(),
            );
        let privacy = if let Some(previous) = previous.filter(|previous| {
            previous.values.codex_privacy_policy == settings.codex_privacy_policy
        }) {
            previous.privacy.clone()
        } else if settings.codex_privacy_policy == super::privacy::CodexPrivacyPolicy::default() {
            None
        } else {
            Some(
                compiler
                    .ok_or(InvalidSettings)?
                    .compile(&settings.codex_privacy_policy)
                    .map_err(|_| InvalidSettings)?,
            )
        };
        // 关闭或没有启用规则时不进入出站管线，保留原始 JSON 字节和重复键语义
        let privacy = privacy.filter(|_| {
            settings.codex_privacy_policy.enabled
                && settings
                    .codex_privacy_policy
                    .rules
                    .iter()
                    .any(|rule| rule.enabled)
        });
        super::validate_request_limits(
            settings.max_waiting_per_key,
            settings.max_waiting_per_account,
            settings.key_queue_timeout_seconds,
            settings.account_queue_timeout_seconds,
            settings.max_same_account_retries,
            settings.max_account_rotations,
            settings.session_affinity_ttl_hours,
        )
        .map_err(|_| InvalidSettings)?;
        let responses_max_decompressed_body_bytes =
            super::response_body_limit(settings.responses_max_decompressed_body_bytes)
                .map_err(|_| InvalidSettings)?;
        let min_codex_client_versions = super::client_min_versions(
            settings.min_codex_desktop_version.as_deref(),
            settings.min_codex_cli_version.as_deref(),
        )
        .map_err(|_| InvalidSettings)?;
        let strategy =
            RotationStrategy::parse(&settings.rotation_strategy).ok_or(InvalidSettings)?;
        let account_selection_policy = AccountSelectionPolicy::new(
            strategy,
            AccountConcurrency::new(settings.max_concurrent_per_account),
        )
        .with_max_rpm_per_account(settings.max_rpm_per_account)
        .with_openai_guardian_reserved_concurrency(settings.openai_guardian_reserved_concurrency)
        .with_account_affinity(settings.account_affinity)
        .with_migrate_session_on_account_loss(settings.migrate_session_on_account_loss)
        .with_max_account_rotations(settings.max_account_rotations)
        .with_session_affinity_ttl(Duration::from_secs(
            u64::from(settings.session_affinity_ttl_hours) * 3600,
        ))
        .with_smart_scheduling(settings.smart_scheduling)
        .with_quota_reset_window_weights(settings.quota_reset_window_weights)
        .with_queue(ConcurrencyQueuePolicy {
            max_waiting: settings.max_waiting_per_account,
            timeout: Duration::from_secs(u64::from(settings.account_queue_timeout_seconds)),
        })
        .with_switch_account_on_queue_failure(settings.switch_account_on_queue_failure);
        let client_queue_policy = ConcurrencyQueuePolicy {
            max_waiting: settings.max_waiting_per_key,
            timeout: Duration::from_secs(u64::from(settings.key_queue_timeout_seconds)),
        };
        settings
            .openai_request_settings
            .validate()
            .map_err(|_| InvalidSettings)?;
        settings
            .openai_websocket_pool
            .validate()
            .map_err(|_| InvalidSettings)?;
        let request_location = settings
            .request_location_enabled
            .then(|| settings.request_location.clone().normalized())
            .transpose()
            .map_err(|_| InvalidSettings)?;
        for models in settings.pricing.values() {
            for price in models.values() {
                price.validate().map_err(|_| InvalidSettings)?;
            }
        }
        Ok(Self {
            prompt_rewrite,
            account_error_protection,
            session_error_protection,
            account_selection_policy,
            client_queue_policy,
            responses_max_decompressed_body_bytes,
            min_codex_client_versions,
            request_location,
            values: settings,
            privacy,
        })
    }
}
