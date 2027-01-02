//! 平台级账号查询和预热配置

use super::CredentialService;
use gateway_admin::{model::problem::ProviderError, ports::provider::ProviderAdminError};
use gateway_core::{
    account::OpaqueProviderData,
    provider_ports::{ProviderWarmupPolicy, WarmupPrompts},
    time::DeploymentTimeZone,
};

fn field<T: serde::de::DeserializeOwned>(
    value: &serde_json::Value,
    path: &'static str,
) -> Result<T, ProviderAdminError> {
    serde_json::from_value(value.clone())
        .map_err(|error| ProviderAdminError::invalid_field(path).with_source(error))
}

pub(super) struct Settings {
    pub(super) background_refresh: bool,
    policy: ProviderWarmupPolicy,
    prompts: WarmupPrompts,
}

impl Settings {
    pub(super) fn parse(data: Option<&OpaqueProviderData>) -> Result<Self, ProviderAdminError> {
        const CRON: &str = "providerSettings.antigravity.warmupCron";
        const MODELS: &str = "providerSettings.antigravity.warmupModels";
        let mut background_refresh = true;
        let mut enabled = false;
        let mut cron = String::new();
        let mut models = Vec::new();
        let mut prompts = WarmupPrompts::default();
        for (key, value) in data
            .into_iter()
            .flat_map(OpaqueProviderData::expose_to_provider)
        {
            match key.as_str() {
                "backgroundRefresh" => {
                    background_refresh =
                        value.as_bool().ok_or(ProviderError::InvalidAccountQuery)?;
                }
                "warmupEnabled" => {
                    enabled = field(value, "providerSettings.antigravity.warmupEnabled")?
                }
                "warmupCron" => cron = field(value, CRON)?,
                "warmupModels" => models = field(value, MODELS)?,
                "warmupPrompts" => {
                    prompts = field(value, "providerSettings.antigravity.warmupPrompts")?
                }
                _ => return Err(ProviderError::InvalidAccountQuery.into()),
            }
        }
        let policy =
            ProviderWarmupPolicy::try_new_multiple(enabled, &cron, models).map_err(|key| {
                ProviderAdminError::invalid_field(match key {
                    "account_warmup_cron" => CRON,
                    _ => MODELS,
                })
            })?;
        Ok(Self {
            background_refresh,
            policy,
            prompts,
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
