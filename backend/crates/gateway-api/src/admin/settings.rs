//! 管理端运行设置、模型定价与 Admin API Key 的 HTTP 接口

use crate::SessionState;

use std::{collections::BTreeMap, fmt};

use axum::{
    Router,
    extract::State,
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
};
use chrono::{DateTime, Utc};
use gateway_admin::model::client_distribution::{
    ClientDownloadPackage, CodexDesktopWindowsDownloads,
};
use gateway_admin::model::settings::{
    ModelMappings as DomainModelMappings, ReplaceRuntimeSettings, RotationStrategy, RuntimeSettings,
};
use gateway_core::metering::{ModelPriceOverride, PricingOverrides};
use gateway_core::routing::{PublicModelId, UpstreamModelId};
use serde::{Deserialize, Serialize};

use super::{
    AdminAuth, AdminError, AdminJson, AdminPath, AdminQuery, AdminResponse, WireValidationError,
};

/// 客户端模型到上游模型的全局精确映射
pub type ModelMappings = BTreeMap<String, String>;
pub type ProviderRequestProfiles = BTreeMap<String, serde_json::Map<String, serde_json::Value>>;
pub type ProviderRequestProfileUpdates =
    BTreeMap<String, Option<serde_json::Map<String, serde_json::Value>>>;

/// HTTP 读写共用的设置字段；仅保留 wire 数值类型与命名
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeSettingsFields {
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schema(value_type = BTreeMap<String, BTreeMap<String, serde_json::Value>>))]
    pub provider_settings: gateway_admin::model::settings::ProviderSettings,
    pub openai_websocket_pool: gateway_core::settings::OpenAiWebSocketPoolSettings,
    pub openai_request_settings: gateway_core::settings::OpenAiRequestSettings,
    pub codex_privacy_policy: gateway_core::settings::privacy::CodexPrivacyPolicy,
    pub request_location_enabled: bool,
    pub request_location: gateway_core::account::RequestLocation,
    pub refresh_margin_seconds: u64,
    pub refresh_concurrency: u64,
    pub max_concurrent_per_account: u64,
    pub max_rpm_per_account: u32,
    pub max_waiting_per_key: u32,
    pub max_waiting_per_account: u32,
    pub key_queue_timeout_seconds: u32,
    pub account_queue_timeout_seconds: u32,
    pub switch_account_on_queue_failure: bool,
    pub max_same_account_retries: u32,
    pub max_retry_after_seconds: u32,
    pub overload_wait_action: gateway_core::settings::OverloadWaitAction,
    pub overload_retry_delays_seconds: Vec<u32>,
    pub openai_guardian_reserved_concurrency: u32,
    pub account_affinity: gateway_core::account::AccountAffinity,
    pub migrate_session_on_account_loss: bool,
    pub max_account_rotations: u32,
    pub session_affinity_ttl_hours: u32,
    pub responses_max_decompressed_body_bytes: u64,
    pub smart_scheduling: gateway_core::account::SmartSchedulingConfig,
    pub quota_reset_window_weights: gateway_core::account::QuotaResetConfig,
    pub require_codex_client: bool,
    pub min_codex_desktop_version: Option<String>,
    pub min_codex_cli_version: Option<String>,
    pub usage_retention_days: u64,
    pub ops_event_retention_days: u64,
    pub audit_retention_days: u64,
    pub prompt_rewrite_rules: Vec<gateway_core::settings::prompt_rewrite::PromptRewriteRule>,
    pub account_error_protection: gateway_core::account::AccountErrorProtection,
    pub session_error_protection: gateway_core::account::SessionErrorProtection,
    pub account_warmup_enabled: bool,
    pub account_warmup_cron: String,
    pub account_warmup_model: Option<String>,
    pub reset_credit_on_low_weekly_quota: bool,
    pub reset_credit_also_on_expiry: bool,
    pub reset_credit_lead_minutes: u32,
    pub reset_credit_max_weekly_remaining_percent: Option<u32>,
}

/// 运行配置投影与设置页字段的聚合响应
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeSettingsView {
    #[serde(flatten)]
    pub values: RuntimeSettingsFields,
    pub config_revision: u64,
    pub smart_scheduling_defaults: gateway_core::account::SmartSchedulingConfig,
    pub quota_reset_window_weights_defaults: gateway_core::account::QuotaResetConfig,
    #[cfg_attr(feature = "openapi", schema(value_type = BTreeMap<String, BTreeMap<String, serde_json::Value>>))]
    pub provider_request_profiles: ProviderRequestProfiles,
    #[cfg_attr(feature = "openapi", schema(value_type = BTreeMap<String, String>))]
    pub model_mappings: ModelMappings,
    #[cfg_attr(feature = "openapi", schema(value_type = gateway_core::account::RotationStrategy))]
    pub rotation_strategy: String,
    pub updated_at: DateTime<Utc>,
    pub updated_at_display: String,
}

/// 原子替换全局运行参数的请求
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpdateRuntimeSettingsRequest {
    #[serde(flatten)]
    pub values: RuntimeSettingsFields,
    pub config_revision: u64,
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schema(value_type = BTreeMap<String, Option<BTreeMap<String, serde_json::Value>>>))]
    pub provider_request_profiles: ProviderRequestProfileUpdates,
    #[cfg_attr(feature = "openapi", schema(value_type = BTreeMap<String, String>))]
    pub model_mappings: ModelMappings,
    #[cfg_attr(feature = "openapi", schema(value_type = gateway_core::account::RotationStrategy))]
    pub rotation_strategy: String,
}

impl UpdateRuntimeSettingsRequest {
    /// 校验公共运行参数
    pub fn validate(&self) -> Result<(), WireValidationError> {
        validate_model_mappings(&self.model_mappings)?;
        if RotationStrategy::parse(&self.rotation_strategy).is_none() {
            return Err(WireValidationError::new("rotationStrategy"));
        }
        self.values.clone().into_values().map(|_| ())
    }

    fn into_command(self) -> Result<ReplaceRuntimeSettings, WireValidationError> {
        validate_model_mappings(&self.model_mappings)?;
        let request_profile_updates =
            normalize_request_profile_updates(self.provider_request_profiles)?;
        Ok(ReplaceRuntimeSettings {
            expected_revision: gateway_admin::model::Revision::new(self.config_revision)
                .map_err(|_| WireValidationError::new("configRevision"))?,
            request_profile_updates,
            model_mappings: domain_model_mappings(self.model_mappings)?,
            rotation_strategy: RotationStrategy::parse(&self.rotation_strategy)
                .ok_or_else(|| WireValidationError::new("rotationStrategy"))?,
            values: self.values.into_values()?,
        })
    }
}

impl From<(RuntimeSettings, crate::time::TimePresenter)> for RuntimeSettingsView {
    fn from((settings, time): (RuntimeSettings, crate::time::TimePresenter)) -> Self {
        let provider_request_profiles = settings
            .request_profiles
            .into_iter()
            .map(|(provider, profile)| (provider.as_str().to_owned(), profile.into_inner()))
            .collect::<ProviderRequestProfiles>();
        Self {
            config_revision: settings.config_revision.get(),
            provider_request_profiles,
            model_mappings: wire_model_mappings(settings.model_mappings),
            smart_scheduling_defaults: gateway_core::account::SmartSchedulingConfig::default(),
            quota_reset_window_weights_defaults: gateway_core::account::QuotaResetConfig::default(),
            rotation_strategy: settings.rotation_strategy.as_str().to_owned(),
            updated_at_display: time.datetime(&settings.updated_at),
            updated_at: settings.updated_at,
            values: settings.values.into(),
        }
    }
}

/// 管理 API Key 状态；状态读取不回显完整值
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AdminApiKeyStatus {
    pub exists: bool,
}

/// 管理 API Key 重新生成响应
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Serialize)]
pub struct RegeneratedAdminApiKey {
    pub key: String,
}

impl fmt::Debug for RegeneratedAdminApiKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RegeneratedAdminApiKey")
            .field("key", &"[REDACTED]")
            .finish()
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::IntoParams), into_params(parameter_in = Query))]
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ClientDownloadsQuery {
    #[cfg_attr(feature = "openapi", param(required = false, default = false))]
    refresh: bool,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct ClientDownloadPackageView {
    #[cfg_attr(feature = "openapi", schema(value_type = gateway_admin::model::client_distribution::ClientArchitecture))]
    architecture: String,
    #[cfg_attr(feature = "openapi", schema(value_type = gateway_admin::model::client_distribution::ClientDownloadSource))]
    source: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    version: Option<String>,
    file_name: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    size_bytes: Option<u64>,
    download_url: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    expires_at: Option<DateTime<Utc>>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    expires_at_display: Option<String>,
}

impl From<(ClientDownloadPackage, crate::time::TimePresenter)> for ClientDownloadPackageView {
    fn from((package, time): (ClientDownloadPackage, crate::time::TimePresenter)) -> Self {
        Self {
            architecture: package.architecture.as_str().to_owned(),
            source: package.source.as_str().to_owned(),
            version: package.version,
            file_name: package.file_name,
            size_bytes: package.size_bytes,
            download_url: package.download_url,
            expires_at_display: package
                .expires_at
                .as_ref()
                .map(|value| time.datetime(value)),
            expires_at: package.expires_at,
        }
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct CodexDesktopWindowsDownloadsView {
    resolved_at: DateTime<Utc>,
    resolved_at_display: String,
    cached: bool,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    warning: Option<String>,
    packages: Vec<ClientDownloadPackageView>,
}

impl From<(CodexDesktopWindowsDownloads, crate::time::TimePresenter)>
    for CodexDesktopWindowsDownloadsView
{
    fn from((downloads, time): (CodexDesktopWindowsDownloads, crate::time::TimePresenter)) -> Self {
        Self {
            resolved_at_display: time.datetime(&downloads.resolved_at),
            resolved_at: downloads.resolved_at,
            cached: downloads.cached,
            warning: downloads.warning,
            packages: downloads
                .packages
                .into_iter()
                .map(|value| ClientDownloadPackageView::from((value, time)))
                .collect(),
        }
    }
}

#[cfg(feature = "openapi")]
pub(crate) fn openapi() -> utoipa::openapi::OpenApi {
    #[derive(utoipa::OpenApi)]
    #[openapi(paths(
        pricing,
        update_pricing,
        preview_pricing_sync,
        sync_pricing,
        settings,
        detect_location,
        client_profile_options,
        preview_client_profile,
        preview_privacy,
        update_settings,
        preview_prompt_rewrite,
        codex_desktop_windows_downloads,
        admin_api_key_status,
        delete_admin_api_key,
        regenerate_admin_api_key
    ))]
    struct Api;
    <Api as utoipa::OpenApi>::openapi()
}

/// 构造固定 GET/POST 设置路由
pub fn router<S>() -> Router<S>
where
    S: SessionState + Clone + Send + Sync + 'static,
{
    Router::new()
        .route(PRICING_PATH, get(pricing::<S>))
        .route(UPDATE_PRICING_PATH, post(update_pricing::<S>))
        .route(PREVIEW_PRICING_SYNC_PATH, post(preview_pricing_sync::<S>))
        .route(SYNC_PRICING_PATH, post(sync_pricing::<S>))
        .route(SETTINGS_PATH, get(settings::<S>))
        .route(DETECT_LOCATION_PATH, post(detect_location::<S>))
        .route(
            CLIENT_PROFILE_OPTIONS_PATH,
            get(client_profile_options::<S>),
        )
        .route(
            PREVIEW_CLIENT_PROFILE_PATH,
            post(preview_client_profile::<S>),
        )
        .route(PREVIEW_PRIVACY_PATH, post(preview_privacy::<S>))
        .route(UPDATE_SETTINGS_PATH, post(update_settings::<S>))
        .route(
            PREVIEW_PROMPT_REWRITE_PATH,
            post(preview_prompt_rewrite::<S>),
        )
        .route(
            CODEX_DESKTOP_WINDOWS_DOWNLOADS_PATH,
            get(codex_desktop_windows_downloads::<S>),
        )
        .route(ADMIN_API_KEY_STATUS_PATH, get(admin_api_key_status::<S>))
        .route(DELETE_ADMIN_API_KEY_PATH, post(delete_admin_api_key::<S>))
        .route(
            REGENERATE_ADMIN_API_KEY_PATH,
            post(regenerate_admin_api_key::<S>),
        )
}

const CODEX_DESKTOP_WINDOWS_DOWNLOADS_PATH: &str =
    "/api/admin/settings/client-downloads/codex-desktop/windows";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = CODEX_DESKTOP_WINDOWS_DOWNLOADS_PATH, params(ClientDownloadsQuery),
    responses((status = 200, body = CodexDesktopWindowsDownloadsView))
))]
async fn codex_desktop_windows_downloads<S>(
    _auth: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<ClientDownloadsQuery>,
) -> impl IntoResponse
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let downloads = state
        .admin_services()
        .client_distribution()
        .codex_desktop_windows(query.refresh)
        .await;
    AdminResponse::new(
        StatusCode::OK,
        CodexDesktopWindowsDownloadsView::from((downloads, time)),
    )
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PricingUpdateRequest {
    provider: String,
    models: Vec<String>,
    change: PricingChangeRequest,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "camelCase", deny_unknown_fields)]
enum PricingChangeRequest {
    Replace {
        pricing: ModelPriceOverride,
    },
    Multiplier {
        #[serde(rename = "multiplierBps")]
        multiplier_bps: u32,
    },
    Reset {},
    Delete {},
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PricingCatalogView {
    supported_bands: BTreeMap<String, Vec<String>>,
    #[cfg_attr(feature = "openapi", schema(value_type = BTreeMap<String, BTreeMap<String, ModelPriceOverride>>))]
    defaults: PricingOverrides,
    #[cfg_attr(feature = "openapi", schema(value_type = BTreeMap<String, BTreeMap<String, ModelPriceOverride>>))]
    overrides: PricingOverrides,
    #[cfg_attr(feature = "openapi", schema(value_type = BTreeMap<String, BTreeMap<String, ModelPriceOverride>>))]
    synced: PricingOverrides,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    synced_at: Option<DateTime<Utc>>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    synced_at_display: Option<String>,
}

const PRICING_PATH: &str = "/api/admin/settings/pricing";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = PRICING_PATH,
    responses((status = 200, body = PricingCatalogView))
))]
async fn pricing<S>(
    _auth: AdminAuth,
    State(state): State<S>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let pricing = state.admin_services().settings().builtin_pricing().await?;
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    Ok(AdminResponse::new(
        StatusCode::OK,
        PricingCatalogView {
            supported_bands: pricing.supported_bands,
            defaults: pricing.defaults,
            overrides: pricing.overrides,
            synced: pricing.synced,
            synced_at_display: pricing.synced_at.as_ref().map(|value| time.datetime(value)),
            synced_at: pricing.synced_at,
        },
    ))
}

const PREVIEW_PRICING_SYNC_PATH: &str = "/api/admin/settings/pricing/sync/preview";

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = PREVIEW_PRICING_SYNC_PATH,
    responses((status = 200, body = gateway_admin::model::pricing::PricingSyncPreview))
))]
async fn preview_pricing_sync<S>(
    _auth: AdminAuth,
    State(state): State<S>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let preview = state
        .admin_services()
        .settings()
        .preview_pricing_sync()
        .await?;
    Ok(AdminResponse::new(StatusCode::OK, preview))
}

const SYNC_PRICING_PATH: &str = "/api/admin/settings/pricing/sync";

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = SYNC_PRICING_PATH,
    request_body = gateway_admin::model::pricing::SyncPricing,
    responses((status = 204))
))]
async fn sync_pricing<S>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(command): AdminJson<gateway_admin::model::pricing::SyncPricing>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    state
        .admin_services()
        .settings()
        .sync_pricing(&auth.context().mutation_context(), command)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

const UPDATE_PRICING_PATH: &str = "/api/admin/settings/pricing/update";

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = UPDATE_PRICING_PATH,
    request_body = PricingUpdateRequest,
    responses((status = 204))
))]
async fn update_pricing<S>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<PricingUpdateRequest>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    use gateway_admin::model::pricing::{PricingChange, UpdatePricing};
    let change = match request.change {
        PricingChangeRequest::Replace { pricing } => PricingChange::Replace(pricing),
        PricingChangeRequest::Multiplier { multiplier_bps } => {
            PricingChange::Multiplier(multiplier_bps)
        }
        PricingChangeRequest::Reset {} => PricingChange::Reset,
        PricingChangeRequest::Delete {} => PricingChange::Delete,
    };
    state
        .admin_services()
        .settings()
        .update_pricing(
            &auth.context().mutation_context(),
            UpdatePricing {
                provider: request.provider,
                models: request.models,
                change,
            },
        )
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

const SETTINGS_PATH: &str = "/api/admin/settings";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = SETTINGS_PATH,
    responses((status = 200, body = RuntimeSettingsView))
))]
async fn settings<S>(
    _auth: AdminAuth,
    State(state): State<S>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let result = state.admin_services().settings().builtin_load().await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        RuntimeSettingsView::from((result, time)),
    ))
}

const UPDATE_SETTINGS_PATH: &str = "/api/admin/settings/update";

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = UPDATE_SETTINGS_PATH,
    request_body = UpdateRuntimeSettingsRequest,
    responses(
        (status = 200, body = RuntimeSettingsView),
        (status = 409, description = "运行设置版本冲突", body = gateway_admin::model::problem::Problem, content_type = "application/problem+json")
    )
))]
async fn update_settings<S>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<UpdateRuntimeSettingsRequest>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let command = request.into_command()?;
    let result = state
        .admin_services()
        .settings()
        .builtin_replace(&auth.context().mutation_context(), command)
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        RuntimeSettingsView::from((result, time)),
    ))
}

const ADMIN_API_KEY_STATUS_PATH: &str = "/api/admin/settings/admin-api-key";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = ADMIN_API_KEY_STATUS_PATH,
    responses((status = 200, body = AdminApiKeyStatus))
))]
async fn admin_api_key_status<S>(
    _auth: AdminAuth,
    State(state): State<S>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let exists = state
        .admin_services()
        .settings()
        .admin_api_key_exists()
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        AdminApiKeyStatus { exists },
    ))
}

const REGENERATE_ADMIN_API_KEY_PATH: &str = "/api/admin/settings/admin-api-key/regenerate";

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = REGENERATE_ADMIN_API_KEY_PATH,
    responses((status = 200, body = RegeneratedAdminApiKey))
))]
async fn regenerate_admin_api_key<S>(
    auth: AdminAuth,
    State(state): State<S>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let result = state
        .admin_services()
        .settings()
        .regenerate_admin_api_key(&auth.context().mutation_context())
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        RegeneratedAdminApiKey {
            key: result.key.expose_for_response().to_owned(),
        },
    ))
}

const DELETE_ADMIN_API_KEY_PATH: &str = "/api/admin/settings/admin-api-key/delete";

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = DELETE_ADMIN_API_KEY_PATH,
    responses((status = 204))
))]
async fn delete_admin_api_key<S>(
    auth: AdminAuth,
    State(state): State<S>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    state
        .admin_services()
        .settings()
        .delete_admin_api_key(&auth.context().mutation_context())
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

fn validate_model_mappings(mappings: &ModelMappings) -> Result<(), WireValidationError> {
    gateway_admin::model::settings::validate_model_mappings(
        mappings
            .iter()
            .map(|(requested, upstream)| (requested.as_str(), upstream.as_str())),
    )
    .map_err(|_| WireValidationError::new("modelMappings"))
}

fn domain_model_mappings(
    mappings: ModelMappings,
) -> Result<DomainModelMappings, WireValidationError> {
    mappings
        .into_iter()
        .map(|(requested, upstream)| {
            Ok((
                PublicModelId::new(requested)
                    .map_err(|_| WireValidationError::new("modelMappings"))?,
                UpstreamModelId::new(upstream)
                    .map_err(|_| WireValidationError::new("modelMappings"))?,
            ))
        })
        .collect()
}

fn wire_model_mappings(mappings: DomainModelMappings) -> ModelMappings {
    mappings
        .into_iter()
        .map(|(requested, upstream)| (requested.to_string(), upstream.to_string()))
        .collect()
}

fn normalize_request_profile_updates(
    profiles: ProviderRequestProfileUpdates,
) -> Result<gateway_admin::model::settings::ProviderRequestProfileUpdates, WireValidationError> {
    profiles
        .into_iter()
        .map(|(provider, profile)| {
            let provider = gateway_core::routing::ProviderKind::new(provider)
                .map_err(|_| WireValidationError::new("providerRequestProfiles"))?;
            Ok((
                provider,
                profile.map(gateway_core::account::OpaqueProviderData::new),
            ))
        })
        .collect()
}

const DETECT_LOCATION_PATH: &str = "/api/admin/settings/location/detect";

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = DETECT_LOCATION_PATH,
    responses((status = 200, body = gateway_admin::model::proxies::ProxyLocationDetection))
))]
async fn detect_location<S>(
    _auth: AdminAuth,
    State(state): State<S>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let result = state
        .admin_services()
        .proxies()
        .probe(gateway_admin::ports::proxy::ProbeRoute::Direct, true)
        .await?;
    Ok(AdminResponse::new(StatusCode::OK, result.location))
}

const CLIENT_PROFILE_OPTIONS_PATH: &str = "/api/admin/settings/client-profiles/{provider}";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = CLIENT_PROFILE_OPTIONS_PATH,
    params(("provider" = String, Path)),
    responses((status = 200, body = BTreeMap<String, serde_json::Value>))
))]
async fn client_profile_options<S>(
    _auth: AdminAuth,
    AdminPath(provider): AdminPath<String>,
    State(state): State<S>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let result = state
        .admin_services()
        .settings()
        .client_profile_options(&provider)
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        client_profile_preview_view(
            result.into_inner(),
            crate::time::TimePresenter::new(state.admin_services().timezone()),
        ),
    ))
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClientProfilePreviewRequest {
    #[cfg_attr(feature = "openapi", schema(value_type = Option<BTreeMap<String, serde_json::Value>>))]
    configuration: Option<serde_json::Map<String, serde_json::Value>>,
}

const PREVIEW_CLIENT_PROFILE_PATH: &str = "/api/admin/settings/client-profiles/{provider}/preview";

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = PREVIEW_CLIENT_PROFILE_PATH,
    params(("provider" = String, Path)),
    request_body = ClientProfilePreviewRequest,
    responses((status = 200, body = BTreeMap<String, serde_json::Value>))
))]
async fn preview_client_profile<S>(
    _auth: AdminAuth,
    AdminPath(provider): AdminPath<String>,
    State(state): State<S>,
    AdminJson(request): AdminJson<ClientProfilePreviewRequest>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let configuration = request
        .configuration
        .map(gateway_core::account::OpaqueProviderData::new);
    let result = state
        .admin_services()
        .settings()
        .preview_client_profile(&provider, configuration.as_ref())
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        client_profile_preview_view(
            result.into_inner(),
            crate::time::TimePresenter::new(state.admin_services().timezone()),
        ),
    ))
}

fn client_profile_preview_view(
    mut profile: serde_json::Map<String, serde_json::Value>,
    time: crate::time::TimePresenter,
) -> serde_json::Map<String, serde_json::Value> {
    for (raw, display) in [
        ("verifiedAt", "verifiedAtDisplay"),
        ("checkedAt", "checkedAtDisplay"),
    ] {
        let value = time.rfc_display(profile.get(raw).and_then(serde_json::Value::as_str));
        profile.insert(display.to_owned(), serde_json::json!(value));
    }
    profile
}

impl RuntimeSettingsFields {
    fn into_values(
        self,
    ) -> Result<gateway_admin::model::settings::RuntimeSettingsValues, WireValidationError> {
        let values = gateway_admin::model::settings::RuntimeSettingsValues {
            provider_settings: self.provider_settings,
            openai_websocket_pool: self.openai_websocket_pool,
            openai_request_settings: self.openai_request_settings,
            codex_privacy_policy: self.codex_privacy_policy,
            request_location_enabled: self.request_location_enabled,
            request_location: self
                .request_location
                .normalized()
                .map_err(|_| WireValidationError::new("requestLocation"))?,
            refresh_margin_seconds: self.refresh_margin_seconds,
            refresh_concurrency: u32::try_from(self.refresh_concurrency)
                .map_err(|_| WireValidationError::new("refreshConcurrency"))?,
            max_concurrent_per_account: u32::try_from(self.max_concurrent_per_account)
                .map_err(|_| WireValidationError::new("maxConcurrentPerAccount"))?,
            max_rpm_per_account: self.max_rpm_per_account,
            max_waiting_per_key: self.max_waiting_per_key,
            max_waiting_per_account: self.max_waiting_per_account,
            key_queue_timeout_seconds: self.key_queue_timeout_seconds,
            account_queue_timeout_seconds: self.account_queue_timeout_seconds,
            switch_account_on_queue_failure: self.switch_account_on_queue_failure,
            max_same_account_retries: self.max_same_account_retries,
            max_retry_after_seconds: self.max_retry_after_seconds,
            overload_wait_action: self.overload_wait_action,
            overload_retry_delays_seconds: self.overload_retry_delays_seconds,
            openai_guardian_reserved_concurrency: self.openai_guardian_reserved_concurrency,
            account_affinity: self.account_affinity,
            migrate_session_on_account_loss: self.migrate_session_on_account_loss,
            max_account_rotations: self.max_account_rotations,
            session_affinity_ttl_hours: self.session_affinity_ttl_hours,
            responses_max_decompressed_body_bytes: self.responses_max_decompressed_body_bytes,
            smart_scheduling: self.smart_scheduling,
            quota_reset_window_weights: self.quota_reset_window_weights,
            require_codex_client: self.require_codex_client,
            min_codex_desktop_version: self.min_codex_desktop_version,
            min_codex_cli_version: self.min_codex_cli_version,
            usage_retention_days: u32::try_from(self.usage_retention_days)
                .map_err(|_| WireValidationError::new("usageRetentionDays"))?,
            ops_event_retention_days: u32::try_from(self.ops_event_retention_days)
                .map_err(|_| WireValidationError::new("opsEventRetentionDays"))?,
            audit_retention_days: u32::try_from(self.audit_retention_days)
                .map_err(|_| WireValidationError::new("auditRetentionDays"))?,
            prompt_rewrite_rules: self.prompt_rewrite_rules,
            account_error_protection: self.account_error_protection,
            session_error_protection: self.session_error_protection,
            account_warmup_enabled: self.account_warmup_enabled,
            account_warmup_cron: self.account_warmup_cron,
            account_warmup_model: self.account_warmup_model,
            reset_credit_on_low_weekly_quota: self.reset_credit_on_low_weekly_quota,
            reset_credit_also_on_expiry: self.reset_credit_also_on_expiry,
            reset_credit_lead_minutes: self.reset_credit_lead_minutes,
            reset_credit_max_weekly_remaining_percent: self
                .reset_credit_max_weekly_remaining_percent,
        };
        values.validate().map_err(settings_validation_error)?;
        Ok(values)
    }
}

impl From<gateway_admin::model::settings::RuntimeSettingsValues> for RuntimeSettingsFields {
    fn from(settings: gateway_admin::model::settings::RuntimeSettingsValues) -> Self {
        crate::admin::settings::RuntimeSettingsFields {
            provider_settings: settings.provider_settings,
            openai_websocket_pool: settings.openai_websocket_pool,
            openai_request_settings: settings.openai_request_settings,
            codex_privacy_policy: settings.codex_privacy_policy,
            request_location_enabled: settings.request_location_enabled,
            request_location: settings.request_location,
            refresh_margin_seconds: settings.refresh_margin_seconds,
            refresh_concurrency: u64::from(settings.refresh_concurrency),
            max_concurrent_per_account: u64::from(settings.max_concurrent_per_account),
            max_rpm_per_account: settings.max_rpm_per_account,
            max_waiting_per_key: settings.max_waiting_per_key,
            max_waiting_per_account: settings.max_waiting_per_account,
            key_queue_timeout_seconds: settings.key_queue_timeout_seconds,
            account_queue_timeout_seconds: settings.account_queue_timeout_seconds,
            switch_account_on_queue_failure: settings.switch_account_on_queue_failure,
            max_same_account_retries: settings.max_same_account_retries,
            max_retry_after_seconds: settings.max_retry_after_seconds,
            overload_wait_action: settings.overload_wait_action,
            overload_retry_delays_seconds: settings.overload_retry_delays_seconds,
            openai_guardian_reserved_concurrency: settings.openai_guardian_reserved_concurrency,
            account_affinity: settings.account_affinity,
            migrate_session_on_account_loss: settings.migrate_session_on_account_loss,
            max_account_rotations: settings.max_account_rotations,
            session_affinity_ttl_hours: settings.session_affinity_ttl_hours,
            responses_max_decompressed_body_bytes: settings.responses_max_decompressed_body_bytes,
            smart_scheduling: settings.smart_scheduling,
            quota_reset_window_weights: settings.quota_reset_window_weights,
            require_codex_client: settings.require_codex_client,
            min_codex_desktop_version: settings.min_codex_desktop_version,
            min_codex_cli_version: settings.min_codex_cli_version,
            usage_retention_days: u64::from(settings.usage_retention_days),
            ops_event_retention_days: u64::from(settings.ops_event_retention_days),
            audit_retention_days: u64::from(settings.audit_retention_days),
            prompt_rewrite_rules: settings.prompt_rewrite_rules,
            account_error_protection: settings.account_error_protection,
            session_error_protection: settings.session_error_protection,
            account_warmup_enabled: settings.account_warmup_enabled,
            account_warmup_cron: settings.account_warmup_cron,
            account_warmup_model: settings.account_warmup_model,
            reset_credit_on_low_weekly_quota: settings.reset_credit_on_low_weekly_quota,
            reset_credit_also_on_expiry: settings.reset_credit_also_on_expiry,
            reset_credit_lead_minutes: settings.reset_credit_lead_minutes,
            reset_credit_max_weekly_remaining_percent: settings
                .reset_credit_max_weekly_remaining_percent,
        }
    }
}

fn settings_validation_error(field: &'static str) -> WireValidationError {
    WireValidationError::new(match field {
        "prompt_rewrite_rules" => "promptRewriteRules",
        "account_error_protection" => "accountErrorProtection",
        "session_error_protection" => "sessionErrorProtection",
        "account_warmup_enabled" => "accountWarmupEnabled",
        "account_warmup_model" => "accountWarmupModel",
        "reset_credit_also_on_expiry" => "resetCreditAlsoOnExpiry",
        "reset_credit_lead_minutes" => "resetCreditLeadMinutes",
        "reset_credit_max_weekly_remaining_percent" => "resetCreditMaxWeeklyRemainingPercent",
        "account_warmup_cron" => "accountWarmupCron",
        "audit_retention_days" => "auditRetentionDays",
        "key_queue_timeout_seconds" => "keyQueueTimeoutSeconds",
        "account_queue_timeout_seconds" => "accountQueueTimeoutSeconds",
        "max_same_account_retries" => "maxSameAccountRetries",
        "max_account_rotations" => "maxAccountRotations",
        "max_concurrent_per_account" => "maxConcurrentPerAccount",
        "max_rpm_per_account" => "maxRpmPerAccount",
        "max_waiting_per_account" => "maxWaitingPerAccount",
        "max_waiting_per_key" => "maxWaitingPerKey",
        "min_codex_cli_version" => "minCodexCliVersion",
        "min_codex_desktop_version" => "minCodexDesktopVersion",
        "openai_websocket_pool.max_age_ms" => "openaiWebsocketPool.maxAgeMs",
        "openai_websocket_pool.max_connecting" => "openaiWebsocketPool.maxConnecting",
        "openai_websocket_pool.fast_path_budget_ms" => "openaiWebsocketPool.fastPathBudgetMs",
        "openai_websocket_pool.idle_timeout_ms" => "openaiWebsocketPool.idleTimeoutMs",
        "openai_request_settings.request_country" => "openaiRequestSettings.requestCountry",
        "openai_request_settings.residency" => "openaiRequestSettings.residency",
        "openai_request_settings.account_routing_override" => {
            "openaiRequestSettings.accountRoutingOverride"
        }
        "account_affinity" => "accountAffinity",
        "migrate_session_on_account_loss" => "migrateSessionOnAccountLoss",
        "openai_guardian_reserved_concurrency" => "openaiGuardianReservedConcurrency",
        "session_affinity_ttl_hours" => "sessionAffinityTtlHours",
        "ops_event_retention_days" => "opsEventRetentionDays",
        "refresh_concurrency" => "refreshConcurrency",
        "refresh_margin_seconds" => "refreshMarginSeconds",
        "request_location" => "requestLocation",
        "request_location_enabled" => "requestLocationEnabled",
        "responses_max_decompressed_body_bytes" => "responsesMaxDecompressedBodyBytes",
        "smart_scheduling" => "smartScheduling",
        "usage_retention_days" => "usageRetentionDays",
        _ => "settings",
    })
}

const PREVIEW_PRIVACY_PATH: &str = "/api/admin/settings/privacy/preview";

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = PREVIEW_PRIVACY_PATH,
    request_body = gateway_core::settings::privacy::PrivacyPreviewRequest,
    responses((status = 200, body = gateway_core::settings::privacy::PrivacyPreviewResult))
))]
async fn preview_privacy<S>(
    State(state): State<S>,
    _auth: AdminAuth,
    AdminJson(request): AdminJson<gateway_core::settings::privacy::PrivacyPreviewRequest>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let result = state
        .admin_services()
        .settings()
        .preview_privacy_policy(request)
        .await?;
    Ok(AdminResponse::new(StatusCode::OK, result))
}

const PREVIEW_PROMPT_REWRITE_PATH: &str = "/api/admin/settings/prompt-rewrite/preview";

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = PREVIEW_PROMPT_REWRITE_PATH,
    request_body = gateway_core::settings::prompt_rewrite::PromptRewritePreviewRequest,
    responses((status = 200, body = gateway_core::settings::prompt_rewrite::PromptRewritePreviewResult))
))]
async fn preview_prompt_rewrite<S>(
    State(state): State<S>,
    _auth: AdminAuth,
    AdminJson(request): AdminJson<
        gateway_core::settings::prompt_rewrite::PromptRewritePreviewRequest,
    >,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let result = state
        .admin_services()
        .settings()
        .preview_prompt_rewrite(request)
        .await?;
    Ok(AdminResponse::new(StatusCode::OK, result))
}
