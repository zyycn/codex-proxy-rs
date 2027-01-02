//! 平台级账号查询和预热配置

use super::CredentialService;
use gateway_admin::{model::problem::ProviderError, ports::provider::ProviderAdminError};
use gateway_core::{
    account::OpaqueProviderData,
    provider_ports::{ProviderWarmupPolicy, WarmupPrompts},
    time::DeploymentTimeZone,
};

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Fields {
    #[serde(default = "enabled")]
    background_refresh: bool,
    #[serde(default)]
    warmup_enabled: bool,
    #[serde(default)]
    warmup_cron: String,
    #[serde(default)]
    warmup_models: Vec<String>,
    #[serde(default)]
    warmup_prompts: WarmupPrompts,
}

const fn enabled() -> bool {
    true
}

pub(super) struct Settings {
    pub(super) background_refresh: bool,
    policy: ProviderWarmupPolicy,
    prompts: WarmupPrompts,
}

impl Settings {
    pub(super) fn parse(data: Option<&OpaqueProviderData>) -> Result<Self, ProviderAdminError> {
        let fields = data
            .map(|data| data.expose_to_provider().clone())
            .unwrap_or_default();
        let problem = if fields.keys().any(|k| k.starts_with("warmup")) {
            ProviderError::InvalidWarmupSettings
        } else {
            ProviderError::InvalidAccountQuery
        };
        let fields = serde_json::from_value::<Fields>(serde_json::Value::Object(fields))
            .map_err(|e| ProviderAdminError::from(problem).with_source(e))?;
        let policy = ProviderWarmupPolicy::try_new_multiple(
            fields.warmup_enabled,
            &fields.warmup_cron,
            fields.warmup_models,
        )
        .map_err(|_| ProviderError::InvalidWarmupSettings)?;
        Ok(Self {
            background_refresh: fields.background_refresh,
            policy,
            prompts: fields.warmup_prompts,
        })
    }
}

impl CredentialService {
    /// 定时与重置共用平台短句，未领取定时任务时仅检查账号级重置
    pub(crate) async fn warmup_cycle(
        &self,
        timezone: DeploymentTimeZone,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<(Vec<String>, WarmupPrompts, bool), ProviderAdminError> {
        let settings = self.platform_settings().await?;
        let claimed = settings
            .policy
            .claim_due_slot(self.runtime_policy.as_ref(), &self.kind, timezone, now)
            .await
            .map_err(|e| {
                super::oauth::error(
                    gateway_admin::ports::provider::ProviderAdminErrorKind::Unavailable,
                )
                .with_source(e)
            })?;
        let models = if claimed.is_some() {
            settings.policy.models().to_vec()
        } else {
            Vec::new()
        };
        Ok((models, settings.prompts, settings.background_refresh))
    }
}
