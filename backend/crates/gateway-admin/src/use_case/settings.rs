//! Runtime settings 与管理员 API Key 用例

use std::sync::Arc;

use async_trait::async_trait;
use gateway_core::runtime::SnapshotControl;
use gateway_core::settings::privacy::PrivacyError;
use rand_core::{OsRng, RngCore as _};

use crate::{
    model::{
        AdminError, MutationContext,
        problem::{PricingError, SettingsError},
        settings::{
            AdminApiKey, AdminApiKeyMutation, RegeneratedAdminApiKey, ReplaceRuntimeSettings,
            RuntimeSettings, take_plugin_mappings,
        },
    },
    ports::store::SettingsStore,
};

use super::{map_store_error, publish_committed};

/// 原生页面只管理内置平台，保存完整草稿时也不能覆盖其他平台的配置
#[async_trait]
pub trait BuiltinSettingsService: Send + Sync {
    async fn builtin_load(&self) -> Result<RuntimeSettings, AdminError>;
    async fn builtin_replace(
        &self,
        context: &MutationContext,
        command: ReplaceRuntimeSettings,
    ) -> Result<RuntimeSettings, AdminError>;
    async fn builtin_pricing(&self) -> Result<crate::model::pricing::PricingCatalog, AdminError>;
}

/// SDK 公开服务保持完整的运行设置合同
#[async_trait]
pub trait SettingsService: BuiltinSettingsService {
    async fn preview_prompt_rewrite(
        &self,
        request: gateway_core::settings::prompt_rewrite::PromptRewritePreviewRequest,
    ) -> Result<gateway_core::settings::prompt_rewrite::PromptRewritePreviewResult, AdminError>
    {
        request
            .rule
            .preview(&request.text)
            .map_err(|_| SettingsError::RegexInvalid.into())
    }

    async fn preview_privacy_policy(
        &self,
        _request: gateway_core::settings::privacy::PrivacyPreviewRequest,
    ) -> Result<gateway_core::settings::privacy::PrivacyPreviewResult, AdminError> {
        Err(SettingsError::PreviewUnavailable.into())
    }

    async fn preview_pricing_sync(
        &self,
    ) -> Result<crate::model::pricing::PricingSyncPreview, AdminError>;
    async fn sync_pricing(
        &self,
        context: &MutationContext,
        command: crate::model::pricing::SyncPricing,
    ) -> Result<(), AdminError>;
    async fn pricing(&self) -> Result<crate::model::pricing::PricingCatalog, AdminError>;
    async fn update_pricing(
        &self,
        context: &MutationContext,
        command: crate::model::pricing::UpdatePricing,
    ) -> Result<(), AdminError>;
    async fn client_profile_options(
        &self,
        _provider: &str,
    ) -> Result<gateway_core::account::OpaqueProviderData, AdminError> {
        Err(SettingsError::ProfileUnsupported.into())
    }
    async fn preview_client_profile(
        &self,
        _provider: &str,
        _configuration: Option<&gateway_core::account::OpaqueProviderData>,
    ) -> Result<gateway_core::account::OpaqueProviderData, AdminError> {
        Err(SettingsError::ProfileUnsupported.into())
    }
    async fn load(&self) -> Result<RuntimeSettings, AdminError>;
    async fn replace(
        &self,
        context: &MutationContext,
        command: ReplaceRuntimeSettings,
    ) -> Result<RuntimeSettings, AdminError>;
    async fn admin_api_key_exists(&self) -> Result<bool, AdminError>;
    async fn regenerate_admin_api_key(
        &self,
        context: &MutationContext,
    ) -> Result<RegeneratedAdminApiKey, AdminError>;
    async fn delete_admin_api_key(
        &self,
        context: &MutationContext,
    ) -> Result<AdminApiKeyMutation, AdminError>;
}

pub(crate) struct DefaultSettingsService {
    providers: crate::ports::provider::ProviderAdminRegistry,
    pricing_source: Arc<dyn crate::ports::pricing::PricingSource>,
    store: Arc<dyn SettingsStore>,
    snapshot: Arc<dyn SnapshotControl>,
}

impl DefaultSettingsService {
    fn privacy_policy(
        &self,
    ) -> Result<&dyn crate::ports::provider::PrivacyPolicyAdmin, AdminError> {
        self.providers
            .privacy_policy()
            .map_err(|error| super::map_provider_error(error, "provider registry"))
    }

    fn registered_provider(
        &self,
        provider: &str,
    ) -> Result<std::sync::Arc<dyn crate::ports::provider::ProviderAdmin>, AdminError> {
        let kind = gateway_core::routing::ProviderKind::new(provider)
            .map_err(|_| SettingsError::ProviderInvalid)?;
        self.providers
            .require(&kind)
            .map_err(|error| super::map_provider_error(error, "provider registry"))
    }

    #[must_use]
    pub(crate) fn new(
        store: Arc<dyn SettingsStore>,
        snapshot: Arc<dyn SnapshotControl>,
        providers: crate::ports::provider::ProviderAdminRegistry,
        pricing_source: Arc<dyn crate::ports::pricing::PricingSource>,
    ) -> Self {
        Self {
            providers,
            pricing_source,
            store,
            snapshot,
        }
    }
}

fn validate_settings(command: &ReplaceRuntimeSettings) -> Result<(), AdminError> {
    crate::model::settings::validate_request_profiles(
        command.request_profile_updates.values().map(Option::as_ref),
    )?;
    crate::model::settings::validate_model_mappings(
        command
            .model_mappings
            .iter()
            .map(|(requested, upstream)| (requested.as_str(), upstream.as_str())),
    )
    .map_err(|_| SettingsError::ModelMappingsInvalid)?;
    command.values.validate().map_err(|field| match field {
        "prompt_rewrite_rules" => SettingsError::RegexInvalid.into(),
        "openai_websocket_pool.fast_path_budget_ms" => SettingsError::WsWaitInvalid.into(),
        "openai_websocket_pool.max_age_ms"
        | "openai_websocket_pool.idle_timeout_ms"
        | "openai_websocket_pool.max_connecting" => SettingsError::WsPoolInvalid.into(),
        "openai_request_settings.residency"
        | "openai_request_settings.account_routing_override" => {
            SettingsError::HeadersInvalid.into()
        }
        "openai_request_settings.request_country" => SettingsError::CountryInvalid.into(),
        "usage_retention_days" | "ops_event_retention_days" | "audit_retention_days" => {
            SettingsError::RetentionInvalid.into()
        }
        _ => SettingsError::Invalid.into(),
    })
}

fn privacy_error(error: PrivacyError) -> AdminError {
    AdminError::from(SettingsError::PrivacyRuleInvalid {
        index: error.rule_index + 1,
    })
    .with_source(error)
}

#[async_trait]
impl SettingsService for DefaultSettingsService {
    async fn preview_privacy_policy(
        &self,
        request: gateway_core::settings::privacy::PrivacyPreviewRequest,
    ) -> Result<gateway_core::settings::privacy::PrivacyPreviewResult, AdminError> {
        self.privacy_policy()?
            .preview(request)
            .map_err(privacy_error)
    }

    async fn preview_pricing_sync(
        &self,
    ) -> Result<crate::model::pricing::PricingSyncPreview, AdminError> {
        let scope = self.providers.pricing_source_scope();
        let prices = self.pricing_source.fetch(&scope).await?;
        scope.project(prices)
    }

    async fn sync_pricing(
        &self,
        context: &MutationContext,
        command: crate::model::pricing::SyncPricing,
    ) -> Result<(), AdminError> {
        const MAX_SYNC_MODELS: usize = 10_000;
        let count = command
            .models
            .values()
            .map(std::collections::BTreeSet::len)
            .sum::<usize>();
        if count == 0
            || count > MAX_SYNC_MODELS
            || command
                .models
                .values()
                .any(std::collections::BTreeSet::is_empty)
        {
            return Err(PricingError::SelectionInvalid {
                limit: MAX_SYNC_MODELS,
            }
            .into());
        }
        let providers = self.providers.pricing_catalog();
        if command
            .models
            .keys()
            .any(|provider| !providers.contains_key(provider))
        {
            return Err(PricingError::Unsupported.into());
        }
        let mut current = self.preview_pricing_sync().await?;
        if current != command.preview {
            return Err(PricingError::CatalogChanged.into());
        }
        let stored = self
            .store
            .load_pricing()
            .await
            .map_err(|error| map_store_error(error, "model pricing"))?;
        let mut changes = crate::model::pricing::PricingSyncChanges::new();
        for (provider, models) in command.models {
            let selected = changes.entry(provider.clone()).or_default();
            for model in models {
                let price = current
                    .prices
                    .get_mut(&provider)
                    .and_then(|prices| prices.remove(&model));
                if price.is_none()
                    && !stored
                        .synced
                        .get(&provider)
                        .is_some_and(|prices| prices.contains_key(&model))
                {
                    return Err(PricingError::ModelMissing.into());
                }
                selected.insert(model, price);
            }
        }
        let revision = self
            .store
            .sync_pricing(changes, context)
            .await
            .map_err(|error| map_store_error(error, "model pricing sync"))?;
        publish_committed(self.snapshot.as_ref(), revision).await
    }

    async fn pricing(&self) -> Result<crate::model::pricing::PricingCatalog, AdminError> {
        let stored = self
            .store
            .load_pricing()
            .await
            .map_err(|error| map_store_error(error, "model pricing"))?;
        Ok(crate::model::pricing::PricingCatalog {
            supported_bands: self.providers.supported_pricing_bands(),
            defaults: self.providers.pricing_catalog(),
            overrides: stored.overrides,
            synced: stored.synced,
            synced_at: stored.synced_at,
        })
    }

    async fn update_pricing(
        &self,
        context: &MutationContext,
        command: crate::model::pricing::UpdatePricing,
    ) -> Result<(), AdminError> {
        use crate::model::pricing::PricingChange;
        const MAX_UPDATE_MODELS: usize = 500;
        const MAX_MULTIPLIER_BPS: u32 = 1_000_000;
        let catalog = self.pricing().await?;
        let supported = catalog
            .supported_bands
            .get(&command.provider)
            .ok_or(PricingError::Unsupported)?;
        if !(1..=MAX_UPDATE_MODELS).contains(&command.models.len()) {
            return Err(PricingError::SelectionInvalid {
                limit: MAX_UPDATE_MODELS,
            }
            .into());
        }
        if command.models.iter().any(|model| {
            model.is_empty()
                || model.len() > 128
                || model.trim() != model
                || model.chars().any(char::is_whitespace)
                || model.chars().any(char::is_control)
        }) {
            return Err(PricingError::ModelInvalid.into());
        }
        if command.change == PricingChange::Delete
            && command.models.iter().any(|model| {
                catalog
                    .defaults
                    .get(&command.provider)
                    .is_some_and(|models| models.contains_key(model))
            })
        {
            return Err(PricingError::BuiltinDelete.into());
        }
        let defaults = gateway_core::metering::merge_pricing(catalog.defaults, &catalog.synced);
        let defaults = defaults.get(&command.provider);
        match &command.change {
            PricingChange::Replace(pricing) => {
                pricing.validate().map_err(|_| {
                    if pricing.multiplier_bps > MAX_MULTIPLIER_BPS {
                        PricingError::MultiplierInvalid
                    } else {
                        PricingError::BandUnsupported
                    }
                })?;
                if pricing.bands.keys().any(|band| !supported.contains(band)) {
                    return Err(PricingError::BandUnsupported.into());
                }
                if !pricing.bands.contains_key("standard")
                    && command
                        .models
                        .iter()
                        .any(|model| !defaults.is_some_and(|p| p.contains_key(model)))
                {
                    return Err(PricingError::StandardRequired.into());
                }
            }
            PricingChange::Multiplier(bps) if *bps > MAX_MULTIPLIER_BPS => {
                return Err(PricingError::MultiplierInvalid.into());
            }
            PricingChange::Multiplier(_)
                if command.models.iter().any(|model| {
                    !defaults.is_some_and(|p| p.contains_key(model))
                        && !catalog
                            .overrides
                            .get(&command.provider)
                            .and_then(|p| p.get(model))
                            .is_some_and(|p| p.bands.contains_key("standard"))
                }) =>
            {
                return Err(PricingError::StandardRequired.into());
            }
            _ => {}
        }
        let revision = self
            .store
            .update_pricing(command, context)
            .await
            .map_err(|error| map_store_error(error, "model pricing"))?;
        publish_committed(self.snapshot.as_ref(), revision).await
    }

    async fn client_profile_options(
        &self,
        provider: &str,
    ) -> Result<gateway_core::account::OpaqueProviderData, AdminError> {
        let profile_provider = self.registered_provider(provider)?;
        let mut options = profile_provider
            .client_profile_options()
            .map_err(|error| super::map_provider_error(error, "client profile"))?
            .into_inner();
        let configuration = self
            .load()
            .await?
            .client_profile(provider)
            .cloned()
            .or_else(|| profile_provider.default_client_profile())
            .ok_or_else(|| AdminError::internal("通用客户端身份尚未初始化"))?;
        options.insert(
            "globalConfiguration".to_owned(),
            serde_json::Value::Object(configuration.into_inner()),
        );
        Ok(gateway_core::account::OpaqueProviderData::new(options))
    }

    async fn preview_client_profile(
        &self,
        provider: &str,
        configuration: Option<&gateway_core::account::OpaqueProviderData>,
    ) -> Result<gateway_core::account::OpaqueProviderData, AdminError> {
        let profile_provider = self.registered_provider(provider)?;
        let independent = configuration.filter(|key| {
            gateway_core::settings::request_profiles::inherited_fields(key).is_none()
        });
        let preview = if let Some(key) = independent {
            profile_provider.preview_key_client_profile(key, None)
        } else {
            let global = self
                .load()
                .await?
                .client_profile(provider)
                .cloned()
                .or_else(|| profile_provider.default_client_profile())
                .ok_or_else(|| AdminError::internal("通用客户端身份尚未初始化"))?;
            if let Some(key) = configuration {
                profile_provider.preview_key_client_profile(key, Some(&global))
            } else {
                profile_provider.preview_client_profile(&global)
            }
        }
        .map_err(|error| super::map_provider_error(error, "client profile"))?;
        let mut preview = preview.into_inner();
        preview.insert(
            "source".to_owned(),
            serde_json::Value::from(if independent.is_some() {
                "override"
            } else {
                "global"
            }),
        );
        Ok(gateway_core::account::OpaqueProviderData::new(preview))
    }

    async fn load(&self) -> Result<RuntimeSettings, AdminError> {
        self.store
            .load_runtime_settings()
            .await
            .map_err(|error| map_store_error(error, "runtime settings"))
    }

    async fn replace(
        &self,
        context: &MutationContext,
        command: ReplaceRuntimeSettings,
    ) -> Result<RuntimeSettings, AdminError> {
        self.replace_with_current(context, command, None).await
    }

    async fn admin_api_key_exists(&self) -> Result<bool, AdminError> {
        self.store
            .admin_api_key_exists()
            .await
            .map_err(|error| map_store_error(error, "administrator API key"))
    }

    async fn regenerate_admin_api_key(
        &self,
        context: &MutationContext,
    ) -> Result<RegeneratedAdminApiKey, AdminError> {
        let mut bytes = [0_u8; 32];
        OsRng.fill_bytes(&mut bytes);
        let key = AdminApiKey::new(format!("admin-{}", hex::encode(bytes)));
        let mutation = self
            .store
            .replace_admin_api_key(key.clone(), context)
            .await
            .map_err(|error| map_store_error(error, "administrator API key"))?;
        publish_committed(self.snapshot.as_ref(), mutation.config_revision).await?;
        Ok(RegeneratedAdminApiKey { mutation, key })
    }

    async fn delete_admin_api_key(
        &self,
        context: &MutationContext,
    ) -> Result<AdminApiKeyMutation, AdminError> {
        let mutation = self
            .store
            .delete_admin_api_key(context)
            .await
            .map_err(|error| map_store_error(error, "administrator API key"))?;
        publish_committed(self.snapshot.as_ref(), mutation.config_revision).await?;
        Ok(mutation)
    }
}

fn builtin_settings(mut settings: RuntimeSettings) -> RuntimeSettings {
    take_plugin_mappings(&mut settings.model_mappings);
    settings.request_profiles.retain(|id, _| !id.is_plugin());
    settings
        .values
        .provider_settings
        .retain(|id, _| !id.is_plugin());
    settings
}

#[async_trait]
impl BuiltinSettingsService for DefaultSettingsService {
    async fn builtin_load(&self) -> Result<RuntimeSettings, AdminError> {
        self.load().await.map(builtin_settings)
    }

    async fn builtin_replace(
        &self,
        context: &MutationContext,
        mut command: ReplaceRuntimeSettings,
    ) -> Result<RuntimeSettings, AdminError> {
        if command
            .request_profile_updates
            .keys()
            .chain(command.values.provider_settings.keys())
            .any(|id| id.is_plugin())
        {
            return Err(SettingsError::ProviderReadOnly.into());
        }
        // 预读同时用于恢复保留项与校验画像，提交仍在同一事务内复核草稿版本
        let mut current = self.load().await?;
        if command.expected_revision > current.config_revision {
            return Err(SettingsError::Changed.into());
        }
        let reserved = take_plugin_mappings(&mut current.model_mappings);
        if command.model_mappings.iter().any(|(name, target)| {
            name.is_plugin_qualified()
                || gateway_core::routing::PublicModelId::qualified(target.as_str())
                || reserved.contains_key(name)
                || reserved.contains_key(target.as_str())
        }) {
            return Err(SettingsError::ReservedMapping.into());
        }
        command.model_mappings.extend(reserved);
        self.replace_with_current(context, command, Some(current))
            .await
            .map(builtin_settings)
    }

    async fn builtin_pricing(&self) -> Result<crate::model::pricing::PricingCatalog, AdminError> {
        let mut catalog = self.pricing().await?;
        catalog
            .overrides
            .retain(|id, _| catalog.defaults.contains_key(id));
        catalog
            .synced
            .retain(|id, _| catalog.defaults.contains_key(id));
        Ok(catalog)
    }
}

impl DefaultSettingsService {
    async fn replace_with_current(
        &self,
        context: &MutationContext,
        mut command: ReplaceRuntimeSettings,
        current: Option<RuntimeSettings>,
    ) -> Result<RuntimeSettings, AdminError> {
        validate_settings(&command)?;
        if command.values.codex_privacy_policy != Default::default() {
            self.privacy_policy()?
                .compile(&command.values.codex_privacy_policy)
                .map_err(privacy_error)?;
        }
        if !command.request_profile_updates.is_empty()
            || !command.values.provider_settings.is_empty()
        {
            let current = match current {
                Some(settings) => settings,
                None => self.load().await?,
            };
            command.values.provider_settings.retain(|kind, settings| {
                current.values.provider_settings.get(kind) != Some(settings)
            });
            for (kind, settings) in &command.values.provider_settings {
                self.providers
                    .require(kind)
                    .map_err(|error| super::map_provider_error(error, "provider settings"))?
                    .validate_settings(settings)
                    .map_err(|error| super::map_provider_error(error, "provider settings"))?;
            }
            for (kind, update) in &command.request_profile_updates {
                let provider = self
                    .providers
                    .require(kind)
                    .map_err(|error| super::map_provider_error(error, "client profile"))?;
                if let Some(profile) = update
                    && current.request_profiles.get(kind) != Some(profile)
                {
                    provider
                        .preview_client_profile(profile)
                        .map_err(|error| super::map_provider_error(error, "client profile"))?;
                }
            }
            command.request_profile_updates.retain(|kind, update| {
                update
                    .as_ref()
                    .is_none_or(|profile| current.request_profiles.get(kind) != Some(profile))
            });
        }
        let settings = self
            .store
            .replace_runtime_settings(command, context)
            .await
            .map_err(|error| {
                if matches!(
                    error.kind(),
                    crate::ports::store::AdminStoreErrorKind::Conflict
                        | crate::ports::store::AdminStoreErrorKind::StaleRevision
                ) {
                    AdminError::from(SettingsError::Changed).with_source(error)
                } else {
                    map_store_error(error, "runtime settings")
                }
            })?;
        publish_committed(self.snapshot.as_ref(), settings.config_revision).await?;
        Ok(settings)
    }
}
