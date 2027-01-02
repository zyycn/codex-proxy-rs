//! 管理控制面 HTTP 接口的测试入口

mod plugins;
mod upstream_info;
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use futures::future::BoxFuture;
use gateway_admin::{
    AdminConfig, AdminServices, ClientConfig, InitialAdminPassword,
    model::{
        MutationContext, Revision,
        account_groups::{
            AccountGroupAccountSummary, AccountGroupCapacity, AccountGroupColor,
            AccountGroupListQuery, AccountGroupMemberFact, AccountGroupMutation,
            AccountGroupOptionsPage, AccountGroupPage, AccountGroupRecord, AccountGroupRef,
            AccountGroupUsage, DeleteAccountGroup, NewAccountGroup, SetAccountGroupEnabled,
            UpdateAccountGroup,
        },
        accounts::{
            AccountListQuery, AccountPage, AccountPageItem, AccountRuntimeSnapshot,
            AccountUpdateResult, AccountUsage, AccountUsageWindowQuery, AccountUsageWindowResult,
            AccountsUpdateResult, BatchUpdateAccounts, DeleteAccounts, UpdateAccount,
        },
        auth::{AdminAuditEvent, AuthSession},
        client_distribution::{
            ClientArchitecture, ClientDownloadPackage, ClientDownloadSource,
            CodexDesktopWindowsDownloads,
        },
        client_keys::{
            ClientKeyListQuery, ClientKeyOptionsPage, ClientKeyOptionsQuery, ClientKeyPage,
            ClientKeyRecord, ClientKeySecret, DeleteClientKey, NewClientKey, SetClientKeyEnabled,
            UpdateClientKey,
        },
        observability::{
            DashboardObservation, DashboardQuery, DecimalAmount, DiagnosticDimension,
            DiagnosticsObservation, Granularity, OpsError, OpsErrorPage, OpsErrorQuery,
            RequestMetricPoint, TimeRange, UsageDetail, UsageFilter, UsageListRecord,
            UsageOverview, UsagePage, UsageQuery, UsageSummaryObservation,
        },
        provider_credentials::{
            AuthorizationCommit, AuthorizationStarted, BuiltinAccountIdentity,
            CompleteAuthorization, CredentialDetails, CredentialImportCommit,
            CredentialImportResult, CredentialMutationResult, CredentialRotationCommit,
            PrepareCredentialImport, PrepareCredentialRefresh, PrepareCredentialRotation,
            PreparedAuthorizationCommit, PreparedCredentialImport, PreparedCredentialRotation,
            ProviderExport, ProviderExportCredentialInput, ProviderModels, ProviderQuota,
        },
        settings::{
            AdminApiKey, AdminApiKeyMutation, ModelMappings, ReplaceRuntimeSettings,
            RotationStrategy, RuntimeSettings,
        },
        system::{SystemOperationAccepted, SystemUpdateDetail, SystemUpdateStatus, SystemVersion},
    },
    ports::{
        client_distribution::ClientDistributionResolver,
        provider::{ProviderAdmin, ProviderAdminError, ProviderAdminErrorKind},
        store::{
            AccountGroupStore, AccountRuntimeStore, AccountStore, AdminAccountStorePorts,
            AdminStoreError, AdminStoreErrorKind, AdminStorePorts, AdminStoreResult, AuthStore,
            ClientKeyStore, ObservabilityStore, SettingsStore,
        },
        system::{
            SystemOperationError, SystemOperationErrorKind, SystemOperations,
            SystemUpdateEventStream,
        },
    },
};
use gateway_api::SessionState;
use gateway_core::{
    account::FastMode,
    account::{AccountStatusFacts, CredentialState, ProviderAccountId, QuotaState},
    engine::{
        execution::{ClientAuthenticationError, ClientKeyVerifier},
        probe::{AccountProbe, AccountProbeError, AccountProbeRequest, AccountProbeResult},
    },
    policy::{ClientApiKeyId, RateLimits},
    routing::{ConfigRevision, ProviderKind, PublicModelId, UpstreamModelId},
    runtime::SnapshotControl,
};

mod account_groups;
mod accounts;
mod auth;
mod client_keys;
mod compression;
mod error_diagnostics;
mod errors;
mod observability;
mod proxies;
mod settings;
mod system;
mod wire;

pub(super) struct ProviderQuotaGate {
    pub entered: tokio::sync::Semaphore,
    pub release: tokio::sync::Semaphore,
}

pub(super) struct AdminTestFixture {
    pub services: AdminServices,
    plugin_ports: Arc<plugins::TestPluginPorts>,
    published_snapshot: gateway_core::runtime::RuntimeSnapshotHandle,
    pub client_key: Arc<Mutex<Option<ClientKeyRecord>>>,
    pub observations: Arc<Mutex<MemoryObservations>>,
    pub auth: Arc<MemoryAuthStore>,
    pub settings: Arc<MemorySettingsStore>,
    pub usage_records: Arc<Mutex<Vec<UsageListRecord>>>,
    pub usage_detail: Arc<Mutex<Option<UsageDetail>>>,
    pub diagnostics: Arc<Mutex<DiagnosticsObservation>>,
    pub ops_errors: Arc<Mutex<Vec<OpsError>>>,
    pub dashboard_observation: Arc<Mutex<Option<DashboardObservation>>>,
    pub dashboard_summary_range: Arc<Mutex<Option<TimeRange>>>,
    pub provider_error: Arc<Mutex<Option<ProviderAdminError>>>,
    pub provider_quota: Arc<Mutex<Option<ProviderQuota>>>,
    pub provider_quota_gate: Arc<Mutex<Option<Arc<ProviderQuotaGate>>>>,
    pub provider_models: Arc<Mutex<Option<ProviderModels>>>,
    pub account: Arc<Mutex<Option<AccountPageItem>>>,
    pub account_update: Arc<Mutex<Option<(UpdateAccount, MutationContext)>>>,
    pub account_usage: Arc<Mutex<Vec<AccountUsage>>>,
}

impl AdminTestFixture {
    pub async fn new() -> Self {
        Self::with_system(Arc::new(UnusedSystem)).await
    }

    pub async fn with_system(system: Arc<dyn SystemOperations>) -> Self {
        Self::with_dependencies(system, None, Default::default(), None).await
    }

    pub async fn with_key_verifier(
        verifier: Arc<dyn ClientKeyVerifier>,
        system: Arc<dyn SystemOperations>,
    ) -> Self {
        Self::with_dependencies(system, Some(verifier), Default::default(), None).await
    }

    pub async fn with_timezone(timezone: gateway_core::time::DeploymentTimeZone) -> Self {
        Self::with_dependencies(Arc::new(UnusedSystem), None, timezone, None).await
    }

    async fn with_dependencies(
        system: Arc<dyn SystemOperations>,
        verifier: Option<Arc<dyn ClientKeyVerifier>>,
        timezone: gateway_core::time::DeploymentTimeZone,
        relay_probe: Option<Arc<dyn gateway_admin::ports::system::RelayProbe>>,
    ) -> Self {
        let api_key = Arc::new(Mutex::new(None));
        let auth = Arc::new(MemoryAuthStore::new(api_key.clone()));
        let settings = Arc::new(MemorySettingsStore::new(api_key));
        let client_key = Arc::new(Mutex::new(None));
        let client_keys = Arc::new(MemoryClientKeyStore(client_key.clone()));
        let observations = Arc::new(Mutex::new(MemoryObservations::default()));
        let account_groups = Arc::new(MemoryAccountGroupStore::new());
        let usage_records = Arc::new(Mutex::new(Vec::new()));
        let usage_detail = Arc::new(Mutex::new(None));
        let diagnostics = Arc::new(Mutex::new(DiagnosticsObservation::default()));
        let ops_errors = Arc::new(Mutex::new(Vec::new()));
        let dashboard_observation = Arc::new(Mutex::new(None));
        let dashboard_summary_range = Arc::new(Mutex::new(None));
        let provider_error = Arc::new(Mutex::new(None));
        let account = Arc::new(Mutex::new(None));
        let account_update = Arc::new(Mutex::new(None));
        let account_usage = Arc::new(Mutex::new(Vec::new()));
        let unused = Arc::new(UnusedStore {
            observations: observations.clone(),
            usage_records: Arc::clone(&usage_records),
            usage_detail: Arc::clone(&usage_detail),
            diagnostics: Arc::clone(&diagnostics),
            ops_errors: Arc::clone(&ops_errors),
            dashboard_observation: Arc::clone(&dashboard_observation),
            dashboard_summary_range: Arc::clone(&dashboard_summary_range),
            account: Arc::clone(&account),
            account_update: account_update.clone(),
            account_usage: Arc::clone(&account_usage),
        });
        let plugin_ports = Arc::new(plugins::TestPluginPorts::default());
        let published_snapshot = gateway_core::runtime::RuntimeSnapshotHandle::default();
        let stores = AdminStorePorts::new(
            AdminAccountStorePorts::new(
                unused.clone(),
                unused.clone(),
                account_groups.clone(),
                unused.clone(),
                Arc::new(proxies::MemoryProxies::default()),
            ),
            auth.clone(),
            client_keys.clone(),
            unused.clone(),
            unused,
            settings.clone(),
            gateway_admin::ports::backup::BackupStorePorts::disabled(),
            Arc::new(UnusedSystem),
            plugin_ports.clone(),
            plugin_ports.clone(),
            plugin_ports.clone(),
            plugin_ports.clone(),
            uuid::Uuid::now_v7().to_string(),
            Arc::new(ImportProgress::default()),
        );
        let provider_quota = Arc::new(Mutex::new(None));
        let provider_quota_gate = Arc::new(Mutex::new(None));
        let provider_models = Arc::new(Mutex::new(None));
        let providers: Vec<Arc<dyn ProviderAdmin>> = vec![
            Arc::new(UnusedProvider::new(
                "antigravity",
                Arc::clone(&provider_error),
                Arc::clone(&provider_quota),
                Arc::clone(&provider_quota_gate),
                Arc::clone(&provider_models),
            )),
            Arc::new(UnusedProvider::new(
                "openai",
                Arc::clone(&provider_error),
                Arc::clone(&provider_quota),
                Arc::clone(&provider_quota_gate),
                Arc::clone(&provider_models),
            )),
            Arc::new(UnusedProvider::new(
                "xai",
                Arc::clone(&provider_error),
                Arc::clone(&provider_quota),
                Arc::clone(&provider_quota_gate),
                Arc::clone(&provider_models),
            )),
        ];
        let bundle = gateway_admin::initialize(
            AdminConfig {
                session_absolute_ttl_minutes: 30 * 24 * 60,
                session_ttl_minutes: 60,
                default_username: "admin_1".to_owned(),
                default_password: InitialAdminPassword::new("strong-admin-password"),
            },
            ClientConfig::default(),
            stores,
            gateway_admin::AdminRuntimePorts {
                upstream_info: Some(Arc::new(upstream_info::TestPeerInfo(Arc::clone(
                    &provider_quota,
                )))),
                timezone,
                service_middleware: std::sync::Arc::new(|| None),
                plugin_preparation: plugin_ports.clone(),
                plugin_management: plugin_ports.clone(),
                published_snapshot: published_snapshot.clone(),
                plugin_inspector: plugin_ports.clone(),
                plugin_distribution: plugin_ports.clone(),
                pricing_source: Arc::new(StaticPricingSource),
                providers: gateway_admin::ports::provider::ProviderAdminRegistry::new(providers)
                    .unwrap(),
                snapshot: Arc::new(NoopSnapshot),
                account_probe: Arc::new(NoopProbe),
                proxy_probe: Arc::new(proxies::SuccessfulProbe),
                client_distribution: Arc::new(StaticClientDistribution),
                system,
                relay_probe,
                client_key_verifier: verifier.unwrap_or_else(|| Arc::new(UnusedClientKeyVerifier)),
            },
        )
        .await
        .expect("initialize test admin services");
        Self {
            services: bundle.services(),
            plugin_ports,
            published_snapshot,
            client_key,
            observations,
            auth,
            settings,
            usage_records,
            usage_detail,
            diagnostics,
            ops_errors,
            dashboard_observation,
            dashboard_summary_range,
            provider_error,
            provider_quota,
            provider_quota_gate,
            provider_models,
            account,
            account_update,
            account_usage,
        }
    }

    fn router(&self) -> axum::Router {
        crate::support::with_contract(gateway_api::admin::router().with_state(self.state()))
    }

    pub fn state(&self) -> AdminTestState {
        AdminTestState(self.services.clone())
    }
}

struct StaticClientDistribution;

#[async_trait]
impl ClientDistributionResolver for StaticClientDistribution {
    async fn resolve_codex_desktop_windows(&self, _: bool) -> CodexDesktopWindowsDownloads {
        CodexDesktopWindowsDownloads {
            resolved_at: Utc::now(),
            cached: false,
            warning: None,
            packages: vec![ClientDownloadPackage {
                architecture: ClientArchitecture::X64,
                source: ClientDownloadSource::MicrosoftStore,
                version: Some("26.825.6671.0".to_owned()),
                file_name: "OpenAI.Codex_26.825.6671.0_x64__2p2nqsd0c76g0.msix".to_owned(),
                size_bytes: Some(744_250_000),
                download_url:
                    "https://dl.delivery.mp.microsoft.com/filestreamingservice/files/test"
                        .to_owned(),
                expires_at: Some(Utc::now() + Duration::hours(1)),
            }],
        }
    }
}

#[derive(Clone)]
pub(super) struct AdminTestState(AdminServices);

impl SessionState for AdminTestState {
    async fn platform_icon_names(&self) -> std::io::Result<std::collections::HashSet<String>> {
        Ok(["DeepSeek".to_owned()].into())
    }

    fn admin_services(&self) -> &AdminServices {
        &self.0
    }
}

pub(super) struct MemoryAuthStore {
    pub(super) enabled: AtomicBool,
    pub(super) unavailable: AtomicBool,
    password_hash: Mutex<Option<String>>,
    sessions: Mutex<BTreeMap<String, AuthSession>>,
    audits: Mutex<Vec<AdminAuditEvent>>,
    api_key: Arc<Mutex<Option<AdminApiKey>>>,
    fail_audit: AtomicBool,
}

impl MemoryAuthStore {
    fn new(api_key: Arc<Mutex<Option<AdminApiKey>>>) -> Self {
        Self {
            enabled: AtomicBool::new(false),
            unavailable: AtomicBool::new(false),
            password_hash: Mutex::new(None),
            sessions: Mutex::new(BTreeMap::new()),
            audits: Mutex::new(Vec::new()),
            api_key,
            fail_audit: AtomicBool::new(false),
        }
    }

    pub fn insert_session(&self, session_id: &str) {
        self.sessions.lock().expect("sessions").insert(
            session_id.to_owned(),
            AuthSession {
                subject: gateway_admin::model::auth::SessionSubject::Admin {
                    credential_fingerprint: {
                        use base64::Engine as _;
                        use sha2::Digest as _;
                        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
                            sha2::Sha256::digest(
                                self.password_hash
                                    .lock()
                                    .unwrap()
                                    .as_ref()
                                    .unwrap()
                                    .as_bytes(),
                            ),
                        )
                    },
                    admin_user_id: "admin_1".to_owned(),
                },
                renewal: None,
                absolute_expires_at: None,
                expires_at: Utc::now() + Duration::hours(1),
            },
        );
    }

    pub fn set_api_key(&self, value: &str) {
        *self.api_key.lock().expect("API key") = Some(AdminApiKey::new(value));
    }

    pub fn fail_audit(&self, fail: bool) {
        self.fail_audit.store(fail, Ordering::SeqCst);
    }

    pub fn set_session_expiry(&self, session_id: &str, expires_at: chrono::DateTime<Utc>) {
        self.sessions
            .lock()
            .unwrap()
            .get_mut(session_id.split('.').nth(1).unwrap_or(session_id))
            .unwrap()
            .expires_at = expires_at;
    }

    pub fn session_count(&self) -> usize {
        self.sessions.lock().expect("sessions").len()
    }

    pub fn audit_count(&self) -> usize {
        self.audits.lock().expect("audits").len()
    }
}

#[async_trait]
impl AuthStore for MemoryAuthStore {
    async fn load_password_hash(&self, _: &str) -> AdminStoreResult<Option<String>> {
        Ok(self.password_hash.lock().expect("password hash").clone())
    }

    async fn change_password(
        &self,
        _: &str,
        expected_hash: &str,
        password_hash: &str,
        audit: gateway_admin::model::auth::AdminAuditEvent,
    ) -> AdminStoreResult<bool> {
        if self.fail_audit.load(Ordering::SeqCst) {
            return Err(unavailable("audit"));
        }
        let mut stored = self.password_hash.lock().unwrap();
        let Some(credentials) = stored
            .as_mut()
            .filter(|value| value.as_str() == expected_hash)
        else {
            return Ok(false);
        };
        *credentials = password_hash.to_owned();
        self.audits.lock().unwrap().push(audit);
        Ok(true)
    }

    async fn create_password_hash_if_absent(
        &self,
        _: &str,
        password_hash: &str,
    ) -> AdminStoreResult<bool> {
        let mut stored = self.password_hash.lock().expect("password hash");
        if stored.is_some() {
            return Ok(false);
        }
        *stored = Some(password_hash.to_owned());
        Ok(true)
    }

    async fn load_admin_api_key(&self) -> AdminStoreResult<Option<AdminApiKey>> {
        Ok(self.api_key.lock().expect("API key").clone())
    }

    async fn load_session(&self, session_id: &str) -> AdminStoreResult<Option<AuthSession>> {
        Ok(self
            .sessions
            .lock()
            .expect("sessions")
            .get(session_id)
            .cloned())
    }

    async fn store_session(&self, session_id: &str, session: &AuthSession) -> AdminStoreResult<()> {
        self.sessions
            .lock()
            .expect("sessions")
            .insert(session_id.to_owned(), session.clone());
        Ok(())
    }

    async fn compare_exchange_session(
        &self,
        session_id: &str,
        expected: &AuthSession,
        replacement: Option<&AuthSession>,
    ) -> AdminStoreResult<Option<AuthSession>> {
        let mut sessions = self.sessions.lock().unwrap();
        if let Some(session) = sessions.get_mut(session_id) {
            if session.retained_until() <= chrono::Utc::now() {
                return Ok(None);
            }
            if session == expected {
                if let Some(replacement) = replacement {
                    *session = replacement.clone();
                } else {
                    sessions.remove(session_id);
                    return Ok(None);
                }
            }
            return Ok(Some(session.clone()));
        }
        Ok(None)
    }

    async fn delete_session(&self, session_id: &str) -> AdminStoreResult<Option<AuthSession>> {
        Ok(self.sessions.lock().expect("sessions").remove(session_id))
    }

    async fn client_key_enabled(
        &self,
        id: &gateway_core::policy::ClientApiKeyId,
    ) -> AdminStoreResult<bool> {
        if self.unavailable.load(Ordering::SeqCst) {
            return Err(unavailable("key status"));
        }
        Ok(id.as_str() == "key-42" && self.enabled.load(Ordering::SeqCst))
    }

    async fn consume_login_attempt(
        &self,
        _: std::net::IpAddr,
        _: u32,
        _: u32,
        _: std::time::Duration,
    ) -> AdminStoreResult<Option<std::time::Duration>> {
        Ok(None)
    }

    async fn append_audit_event(&self, event: AdminAuditEvent) -> AdminStoreResult<()> {
        if self.fail_audit.load(Ordering::SeqCst) {
            return Err(unavailable("auth audit"));
        }
        self.audits.lock().expect("audits").push(event);
        Ok(())
    }
}

pub(super) struct MemorySettingsStore {
    pricing: Mutex<gateway_admin::model::pricing::StoredPricing>,
    settings: Mutex<RuntimeSettings>,
    api_key: Arc<Mutex<Option<AdminApiKey>>>,
}

struct StaticPricingSource;
#[async_trait]
impl gateway_admin::ports::pricing::PricingSource for StaticPricingSource {
    async fn fetch(
        &self,
        _: &gateway_admin::ports::pricing::PricingSourceScope,
    ) -> Result<gateway_admin::ports::pricing::ExternalPrices, gateway_admin::model::AdminError>
    {
        let price = gateway_admin::ports::pricing::ExternalModelPrice {
            standard: serde_json::from_value(serde_json::json!({
                "input":"2.5","output":"15","cacheRead":"0.25","cacheWrite":"0"
            }))
            .expect("rates"),
            long_context: None,
            has_distinct_audio_input_price: false,
        };
        Ok(std::collections::BTreeMap::from([(
            "openai".into(),
            std::collections::BTreeMap::from([("gpt-5.4".into(), Some(price))]),
        )]))
    }
}

impl MemorySettingsStore {
    fn new(api_key: Arc<Mutex<Option<AdminApiKey>>>) -> Self {
        Self {
            settings: Mutex::new(test_runtime_settings()),
            pricing: Mutex::default(),
            api_key,
        }
    }

    pub fn set_api_key(&self, value: &str) {
        *self.api_key.lock().expect("API key") = Some(AdminApiKey::new(value));
    }
}

#[async_trait]
impl SettingsStore for MemorySettingsStore {
    async fn load_pricing(&self) -> AdminStoreResult<gateway_admin::model::pricing::StoredPricing> {
        Ok(self.pricing.lock().expect("pricing").clone())
    }
    async fn sync_pricing(
        &self,
        changes: gateway_admin::model::pricing::PricingSyncChanges,
        _: &MutationContext,
    ) -> AdminStoreResult<gateway_admin::model::Revision> {
        let mut pricing = self.pricing.lock().expect("pricing");
        for (provider, models) in changes {
            let stored = pricing.synced.entry(provider).or_default();
            for (model, price) in models {
                if let Some(price) = price {
                    stored.insert(model, price);
                } else {
                    stored.remove(&model);
                }
            }
        }
        pricing.synced.retain(|_, models| !models.is_empty());
        pricing.synced_at = Some(Utc::now());
        let mut settings = self.settings.lock().expect("settings");
        settings.config_revision = next_revision(settings.config_revision);
        Ok(settings.config_revision)
    }
    async fn update_pricing(
        &self,
        command: gateway_admin::model::pricing::UpdatePricing,
        _: &MutationContext,
    ) -> AdminStoreResult<gateway_admin::model::Revision> {
        use gateway_admin::model::pricing::PricingChange;
        let mut pricing = self.pricing.lock().expect("pricing");
        let gateway_admin::model::pricing::StoredPricing {
            overrides, synced, ..
        } = &mut *pricing;
        let models = overrides.entry(command.provider.clone()).or_default();
        let source = synced.entry(command.provider).or_default();
        for model in command.models {
            match &command.change {
                PricingChange::Reset => {
                    models.remove(&model);
                }
                PricingChange::Delete => {
                    models.remove(&model);
                    source.remove(&model);
                }
                PricingChange::Replace(p) => {
                    models.insert(model, p.clone());
                }
                PricingChange::Multiplier(bps) => {
                    models
                        .entry(model)
                        .or_insert_with(|| gateway_core::metering::ModelPriceOverride {
                            multiplier_bps: 10_000,
                            bands: Default::default(),
                        })
                        .multiplier_bps = *bps;
                }
            }
        }
        let mut settings = self.settings.lock().expect("settings");
        settings.config_revision = next_revision(settings.config_revision);
        Ok(settings.config_revision)
    }
    async fn load_runtime_settings(&self) -> AdminStoreResult<RuntimeSettings> {
        Ok(self.settings.lock().expect("settings").clone())
    }

    async fn admin_api_key_exists(&self) -> AdminStoreResult<bool> {
        Ok(self.api_key.lock().expect("API key").is_some())
    }

    async fn replace_runtime_settings(
        &self,
        command: ReplaceRuntimeSettings,
        _: &MutationContext,
    ) -> AdminStoreResult<RuntimeSettings> {
        let mut settings = self.settings.lock().expect("settings");
        if command.expected_revision != settings.config_revision {
            return Err(AdminStoreError::new(
                AdminStoreErrorKind::Conflict,
                "runtime settings",
                "settings revision changed",
            ));
        }
        let mut request_profiles = settings.request_profiles.clone();
        for (provider, profile) in command.request_profile_updates {
            if let Some(profile) = profile {
                request_profiles.insert(provider, profile);
            } else {
                request_profiles.remove(&provider);
            }
        }
        let mut values = command.values;
        let mut provider_settings = std::mem::take(&mut settings.values.provider_settings);
        provider_settings.append(&mut values.provider_settings);
        values.provider_settings = provider_settings;
        let updated = RuntimeSettings {
            request_profiles,
            config_revision: next_revision(settings.config_revision),
            model_mappings: command.model_mappings,
            rotation_strategy: command.rotation_strategy,
            updated_at: Utc::now(),
            values,
        };
        *settings = updated.clone();
        Ok(updated)
    }

    async fn replace_admin_api_key(
        &self,
        key: AdminApiKey,
        _: &MutationContext,
    ) -> AdminStoreResult<AdminApiKeyMutation> {
        *self.api_key.lock().expect("API key") = Some(key);
        let revision = self.settings.lock().expect("settings").config_revision;
        Ok(AdminApiKeyMutation {
            config_revision: next_revision(revision),
            exists: true,
        })
    }

    async fn delete_admin_api_key(
        &self,
        _: &MutationContext,
    ) -> AdminStoreResult<AdminApiKeyMutation> {
        *self.api_key.lock().expect("API key") = None;
        let revision = self.settings.lock().expect("settings").config_revision;
        Ok(AdminApiKeyMutation {
            config_revision: next_revision(revision),
            exists: false,
        })
    }
}

pub(super) struct MemoryClientKeyStore(Arc<Mutex<Option<ClientKeyRecord>>>);

#[derive(Default)]
pub(super) struct MemoryObservations {
    pub summary: Option<UsageOverview>,
    pub trend: Option<Vec<RequestMetricPoint>>,
    pub concurrency: Vec<gateway_admin::model::observability::UsageConcurrencyPoint>,
    pub summaries: Vec<(TimeRange, UsageFilter)>,
    pub concurrency_selections: Vec<bool>,
    pub trends: Vec<(TimeRange, UsageFilter)>,
    pub records: Vec<UsageQuery>,
    pub errors: Vec<OpsErrorQuery>,
}

pub(super) const PRIMARY_GROUP_ID: &str = "grp_11111111111111111111111111111111";
pub(super) const SECONDARY_GROUP_ID: &str = "grp_22222222222222222222222222222222";

struct MemoryAccountGroupState {
    revision: Revision,
    groups: BTreeMap<gateway_core::routing::AccountGroupId, AccountGroupRecord>,
}

pub(super) struct MemoryAccountGroupStore {
    state: Mutex<MemoryAccountGroupState>,
}

impl MemoryAccountGroupStore {
    fn new() -> Self {
        let now = Utc::now();
        let primary_id = group_id(PRIMARY_GROUP_ID);
        let secondary_id = group_id(SECONDARY_GROUP_ID);
        let groups = BTreeMap::from([
            (
                primary_id.clone(),
                AccountGroupRecord {
                    permissions: Default::default(),
                    model_access: Default::default(),
                    fast_mode: FastMode::Default,
                    id: primary_id,
                    name: "Alpha routing".to_owned(),
                    description: Some("Primary traffic".to_owned()),
                    color: group_color("#2563ebff"),
                    enabled: true,
                    member_count: 2,
                    provider_counts: BTreeMap::from([
                        ("openai".to_owned(), 1),
                        ("xai".to_owned(), 1),
                    ]),
                    client_key_count: 2,
                    account_summary: account_summary(1, 1, 2),
                    capacity: capacity(Some(0), 1),
                    usage: usage("1.25", "5.5"),
                    created_at: now,
                    updated_at: now,
                },
            ),
            (
                secondary_id.clone(),
                AccountGroupRecord {
                    permissions: Default::default(),
                    model_access: Default::default(),
                    fast_mode: FastMode::Default,
                    id: secondary_id,
                    name: "Beta routing".to_owned(),
                    description: None,
                    color: group_color("#64748B80"),
                    enabled: false,
                    member_count: 0,
                    provider_counts: BTreeMap::new(),
                    client_key_count: 0,
                    account_summary: account_summary(0, 0, 0),
                    capacity: capacity(Some(0), 0),
                    usage: usage("0", "0"),
                    created_at: now,
                    updated_at: now,
                },
            ),
        ]);
        Self {
            state: Mutex::new(MemoryAccountGroupState {
                revision: Revision::new(7).expect("revision"),
                groups,
            }),
        }
    }
}

#[async_trait]
impl AccountGroupStore for MemoryAccountGroupStore {
    async fn list_account_groups(
        &self,
        query: AccountGroupListQuery,
    ) -> AdminStoreResult<AccountGroupPage> {
        let state = self.state.lock().expect("account groups");
        let search = query.search.as_ref().map(|value| value.to_lowercase());
        let mut matching = state
            .groups
            .values()
            .filter(|record| {
                query
                    .enabled
                    .is_none_or(|enabled| record.enabled == enabled)
            })
            .filter(|record| {
                search.as_ref().is_none_or(|search| {
                    record.name.to_lowercase().contains(search)
                        || record
                            .description
                            .as_ref()
                            .is_some_and(|description| description.to_lowercase().contains(search))
                })
            })
            .cloned()
            .collect::<Vec<_>>();
        matching.sort_by(|left, right| left.name.cmp(&right.name));
        let total = matching.len() as u64;
        let page_size = usize::from(query.page_size.get());
        let offset = usize::try_from(query.page.saturating_sub(1))
            .unwrap_or(usize::MAX)
            .saturating_mul(page_size);
        let items = matching.into_iter().skip(offset).take(page_size).collect();
        Ok(AccountGroupPage {
            config_revision: state.revision,
            items,
            total,
            page: query.page,
            page_size: query.page_size.get(),
        })
    }

    async fn list_account_group_options(
        &self,
        query: AccountGroupListQuery,
    ) -> AdminStoreResult<AccountGroupOptionsPage> {
        let state = self.state.lock().expect("account groups");
        let search = query.search.as_ref().map(|value| value.to_lowercase());
        let mut matching = state
            .groups
            .values()
            .filter(|record| {
                query
                    .enabled
                    .is_none_or(|enabled| record.enabled == enabled)
            })
            .filter(|record| {
                search
                    .as_ref()
                    .is_none_or(|search| record.name.to_lowercase().contains(search))
            })
            .map(|record| AccountGroupRef {
                id: record.id.clone(),
                name: record.name.clone(),
                color: record.color.clone(),
                enabled: record.enabled,
            })
            .collect::<Vec<_>>();
        matching.sort_by(|left, right| left.name.cmp(&right.name));
        let total = matching.len() as u64;
        let page_size = usize::from(query.page_size.get());
        let offset = usize::try_from(query.page.saturating_sub(1))
            .unwrap_or(usize::MAX)
            .saturating_mul(page_size);
        let items = matching.into_iter().skip(offset).take(page_size).collect();
        Ok(AccountGroupOptionsPage {
            config_revision: state.revision,
            items,
            total,
            page: query.page,
            page_size: query.page_size.get(),
        })
    }

    async fn load_account_group_members(
        &self,
        group_ids: &[gateway_core::routing::AccountGroupId],
    ) -> AdminStoreResult<Vec<AccountGroupMemberFact>> {
        if !group_ids.iter().any(|id| id.as_str() == PRIMARY_GROUP_ID) {
            return Ok(Vec::new());
        }
        Ok(vec![
            AccountGroupMemberFact {
                inherited_version: None,
                group_id: group_id(PRIMARY_GROUP_ID),
                account_id: "acct_group_ready".to_owned(),
                status: AccountStatusFacts {
                    quota_paused: false,
                    enabled: true,
                    credential_state: CredentialState::Ready,
                    access_token_expires_at: None,
                    quota: QuotaState::default(),
                    cooldown: None,
                    last_error_reason: None,
                    last_error_message: None,
                },
                total_slots: Some(1),
            },
            AccountGroupMemberFact {
                inherited_version: None,
                group_id: group_id(PRIMARY_GROUP_ID),
                account_id: "acct_group_disabled".to_owned(),
                status: AccountStatusFacts {
                    quota_paused: false,
                    enabled: false,
                    credential_state: CredentialState::Ready,
                    access_token_expires_at: None,
                    quota: QuotaState::default(),
                    cooldown: None,
                    last_error_reason: None,
                    last_error_message: None,
                },
                total_slots: Some(1),
            },
        ])
    }

    async fn create_account_group(
        &self,
        command: NewAccountGroup,
        _: &MutationContext,
    ) -> AdminStoreResult<AccountGroupMutation> {
        let mut state = self.state.lock().expect("account groups");
        let now = Utc::now();
        let record = AccountGroupRecord {
            permissions: command.permissions,
            model_access: command.model_access,
            fast_mode: command.fast_mode,
            id: command.id.clone(),
            name: command.name,
            description: command.description,
            color: command.color,
            enabled: true,
            member_count: 0,
            provider_counts: BTreeMap::new(),
            client_key_count: 0,
            account_summary: account_summary(0, 0, 0),
            capacity: capacity(Some(0), 0),
            usage: usage("0", "0"),
            created_at: now,
            updated_at: now,
        };
        state.groups.insert(command.id.clone(), record);
        mutation(&mut state, command.id, true)
    }

    async fn update_account_group(
        &self,
        command: UpdateAccountGroup,
        _: &MutationContext,
    ) -> AdminStoreResult<AccountGroupMutation> {
        let mut state = self.state.lock().expect("account groups");
        let record = state
            .groups
            .get_mut(&command.id)
            .ok_or_else(|| not_found("account group"))?;
        record.name = command.name;
        record.description = command.description;
        record.color = command.color;
        if let Some(fast_mode) = command.fast_mode {
            record.fast_mode = fast_mode;
        }
        if let Some(value) = command.permissions.image_generation {
            record.permissions.image_generation = value;
        }
        if let Some(value) = command.permissions.subagents {
            record.permissions.subagents = value;
        }
        if let Some(value) = command.permissions.sound {
            record.permissions.sound = value;
        }
        if let Some(value) = command.permissions.video_understanding {
            record.permissions.video_understanding = value;
        }
        if let Some(value) = command.permissions.transcription {
            record.permissions.transcription = value;
        }
        if let Some(value) = command.permissions.live {
            record.permissions.live = value;
        }
        if let Some(model_access) = command.model_access {
            record.model_access = model_access;
        }
        record.updated_at = Utc::now();
        mutation(&mut state, command.id, true)
    }

    async fn set_account_group_enabled(
        &self,
        command: SetAccountGroupEnabled,
        _: &MutationContext,
    ) -> AdminStoreResult<AccountGroupMutation> {
        let mut state = self.state.lock().expect("account groups");
        let record = state
            .groups
            .get_mut(&command.id)
            .ok_or_else(|| not_found("account group"))?;
        record.enabled = command.enabled;
        record.updated_at = Utc::now();
        mutation(&mut state, command.id, true)
    }

    async fn delete_account_groups(
        &self,
        commands: Vec<DeleteAccountGroup>,
        _: &MutationContext,
    ) -> AdminStoreResult<gateway_admin::ports::store::DeleteResults> {
        use gateway_admin::model::BatchResult;
        let mut state = self.state.lock().expect("account groups");
        let revision = next_revision(state.revision);
        Ok(commands
            .into_iter()
            .map(|command| {
                if state
                    .groups
                    .get(&command.id)
                    .is_some_and(|group| group.client_key_count > 0)
                {
                    return BatchResult::Completed(Err(AdminStoreError::new(
                        AdminStoreErrorKind::Conflict,
                        gateway_admin::ports::store::CLIENT_KEY_REFERENCE,
                        "private key association",
                    )));
                }
                if state.groups.remove(&command.id).is_none() {
                    return BatchResult::Completed(Err(not_found("account group")));
                }
                state.revision = revision;
                BatchResult::Completed(Ok(revision))
            })
            .collect())
    }
}

fn group_id(value: &str) -> gateway_core::routing::AccountGroupId {
    gateway_core::routing::AccountGroupId::new(value).expect("account group ID")
}

fn mutation(
    state: &mut MemoryAccountGroupState,
    id: gateway_core::routing::AccountGroupId,
    include_record: bool,
) -> AdminStoreResult<AccountGroupMutation> {
    state.revision = next_revision(state.revision);
    Ok(AccountGroupMutation {
        config_revision: state.revision,
        record: include_record.then(|| state.groups.get(&id).expect("group record").clone()),
        id,
    })
}

impl MemoryClientKeyStore {
    // 单条记录夹具只模拟路由测试用到的变更，保留按 ID 查找和写回语义
    fn change(
        &self,
        id: &gateway_core::policy::ClientApiKeyId,
        edit: impl FnOnce(&mut ClientKeyRecord),
    ) -> AdminStoreResult<(Revision, ClientKeyRecord)> {
        let mut key = self.0.lock().unwrap();
        let record = key
            .as_mut()
            .filter(|record| &record.id == id)
            .ok_or_else(|| not_found("client key"))?;
        edit(record);
        Ok((Revision::new(2).unwrap(), record.clone()))
    }
}

#[async_trait]
impl ClientKeyStore for MemoryClientKeyStore {
    async fn budget_reference_accounts(
        &self,
        _: &gateway_core::policy::ClientApiKeyId,
        _: &str,
        _: &str,
    ) -> gateway_admin::ports::store::AdminStoreResult<
        gateway_admin::model::client_keys::BudgetReferenceAccountPage,
    > {
        Err(unavailable("reference accounts"))
    }

    async fn batch_update_client_keys(
        &self,
        command: gateway_admin::model::client_keys::BatchUpdateClientKeys,
        _: gateway_admin::ports::store::BatchClientKeyProfileMerger,
        _: &MutationContext,
    ) -> AdminStoreResult<Revision> {
        let ([id], Some(enabled)) = (command.ids.as_slice(), command.enabled) else {
            return Err(unavailable("client key batch update"));
        };
        self.change(id, |record| record.enabled = enabled)
            .map(|(revision, _)| revision)
    }

    async fn client_key_budget_window(
        &self,
        _: &gateway_core::policy::ClientApiKeyId,
        _: gateway_admin::model::client_keys::ClientKeyBudgetWindowPeriod,
    ) -> gateway_admin::ports::store::AdminStoreResult<
        gateway_admin::model::client_keys::ClientKeyBudgetWindow,
    > {
        Err(gateway_admin::ports::store::AdminStoreError::new(
            gateway_admin::ports::store::AdminStoreErrorKind::Unavailable,
            "client key",
            "unused budget window",
        ))
    }
    async fn set_client_key_budget_window(
        &self,
        _: gateway_admin::model::client_keys::SetClientKeyBudgetWindow,
        _: gateway_admin::model::client_keys::ClientKeyBudgetMutationOrigin,
        _: &MutationContext,
    ) -> gateway_admin::ports::store::AdminStoreResult<u64> {
        Err(gateway_admin::ports::store::AdminStoreError::new(
            gateway_admin::ports::store::AdminStoreErrorKind::Unavailable,
            "client key",
            "unused budget window",
        ))
    }

    async fn update_client_key_budget_limits(
        &self,
        _: gateway_admin::model::client_keys::UpdateClientKeyBudgetLimits,
        _: gateway_admin::model::client_keys::ClientKeyBudgetMutationOrigin,
        _: &MutationContext,
    ) -> AdminStoreResult<Option<Revision>> {
        Err(AdminStoreError::new(
            AdminStoreErrorKind::Unavailable,
            "client key",
            "unused budget update",
        ))
    }

    async fn reset_client_key_budget(
        &self,
        command: gateway_admin::model::client_keys::ResetClientKeyBudget,
        _: gateway_admin::model::client_keys::ClientKeyBudgetMutationOrigin,
        _: &MutationContext,
    ) -> AdminStoreResult<()> {
        use gateway_admin::model::client_keys::ClientKeyBudgetPeriod;
        let mut record = self.0.lock().unwrap();
        let record = record
            .as_mut()
            .filter(|record| record.id == command.id)
            .ok_or_else(|| {
                AdminStoreError::new(AdminStoreErrorKind::NotFound, "client key", "missing key")
            })?;
        if matches!(
            command.period,
            ClientKeyBudgetPeriod::Daily | ClientKeyBudgetPeriod::All
        ) {
            record.budget.daily_used_usd = gateway_core::metering::Decimal::ZERO;
        }
        if matches!(
            command.period,
            ClientKeyBudgetPeriod::Weekly | ClientKeyBudgetPeriod::All
        ) {
            record.budget.weekly_used_usd = gateway_core::metering::Decimal::ZERO;
        }
        Ok(())
    }

    async fn client_key_budget(
        &self,
        id: &gateway_core::policy::ClientApiKeyId,
    ) -> AdminStoreResult<Option<gateway_core::engine::budget::ClientBudgetStatus>> {
        self.get_client_key(id)
            .await
            .map(|key| key.map(|row| row.budget))
    }

    async fn get_client_key(
        &self,
        id: &ClientApiKeyId,
    ) -> AdminStoreResult<Option<ClientKeyRecord>> {
        Ok(self
            .0
            .lock()
            .expect("client key")
            .clone()
            .filter(|key| &key.id == id))
    }

    async fn list_client_key_options(
        &self,
        query: ClientKeyOptionsQuery,
    ) -> AdminStoreResult<ClientKeyOptionsPage> {
        let items = self
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|key| {
                query
                    .group_id
                    .as_ref()
                    .is_none_or(|id| key.groups.iter().any(|group| &group.id == id))
            })
            .map(|key| gateway_admin::model::client_keys::ClientKeyOption {
                id: key.id.clone(),
                name: key.name.clone(),
                prefix: key.prefix.clone(),
                enabled: key.enabled,
            })
            .collect();
        Ok(ClientKeyOptionsPage {
            items,
            next_cursor: None,
        })
    }

    async fn list_client_keys(&self, _: ClientKeyListQuery) -> AdminStoreResult<ClientKeyPage> {
        let record = self.0.lock().expect("client key").clone();
        Ok(ClientKeyPage {
            config_revision: Revision::new(1).expect("revision"),
            total: u64::from(record.is_some()),
            items: record.into_iter().collect(),
            next_cursor: None,
        })
    }

    async fn reveal_client_key(
        &self,
        id: &ClientApiKeyId,
    ) -> AdminStoreResult<Option<ClientKeySecret>> {
        if let Some(record) = self.0.lock().expect("client key").clone() {
            return Ok((record.id == *id)
                .then(|| ClientKeySecret::new(record, format!("sk_{}", "a".repeat(43)))));
        }
        let now = Utc::now();
        Ok(Some(ClientKeySecret::new(
            ClientKeyRecord {
                validity: Default::default(),
                peer_sharing: Default::default(),
                request_profile_overrides: Default::default(),
                budget: Default::default(),
                id: id.clone(),
                name: "revealed".to_owned(),
                label: None,
                groups: Vec::new(),
                provider_kinds: vec![ProviderKind::new("openai").expect("provider kind")],
                prefix: "sk_aaaaaaaaa".to_owned(),
                enabled: true,
                limits: RateLimits::unlimited(),
                last_used_at: None,
                created_at: now,
                updated_at: now,
            },
            format!("sk_{}", "a".repeat(43)),
        )))
    }

    async fn create_client_key(
        &self,
        command: NewClientKey,
        _: &MutationContext,
    ) -> AdminStoreResult<(Revision, ClientKeyRecord)> {
        let now = Utc::now();
        let record = ClientKeyRecord {
            id: command.id,
            name: command.name,
            label: command.label,
            validity: command.validity,
            peer_sharing: command.peer_sharing,
            request_profile_overrides: command.request_profile_overrides,
            limits: command.limits,
            budget: gateway_core::engine::budget::ClientBudgetStatus {
                limits: command.budget,
                ..Default::default()
            },
            groups: Vec::new(),
            provider_kinds: Vec::new(),
            prefix: "sk_fixture".to_owned(),
            enabled: true,
            last_used_at: None,
            created_at: now,
            updated_at: now,
        };
        *self.0.lock().expect("client key") = Some(record.clone());
        Ok((Revision::new(1).unwrap(), record))
    }

    async fn update_client_key(
        &self,
        command: UpdateClientKey,
        _: &MutationContext,
    ) -> AdminStoreResult<(Revision, ClientKeyRecord)> {
        self.change(&command.id, |record| {
            record.name = command.name;
            record.label = command.label;
            record.limits = command.limits;
        })
    }

    async fn set_client_key_enabled(
        &self,
        command: SetClientKeyEnabled,
        _: &MutationContext,
    ) -> AdminStoreResult<(Revision, ClientKeyRecord)> {
        self.change(&command.id, |record| record.enabled = command.enabled)
    }

    async fn delete_client_keys(
        &self,
        commands: Vec<DeleteClientKey>,
        _: &MutationContext,
    ) -> AdminStoreResult<gateway_admin::ports::store::DeleteResults> {
        use gateway_admin::model::BatchResult;
        let mut stopped = false;
        Ok(commands
            .into_iter()
            .map(|command| {
                if stopped {
                    return BatchResult::Skipped;
                }
                if command.id.as_str() == "key-41" {
                    return BatchResult::Completed(Ok(Revision::new(2).unwrap()));
                }
                stopped = true;
                BatchResult::Completed(Err(if command.id.as_str() == "key-42" {
                    AdminStoreError::new(
                        AdminStoreErrorKind::Conflict,
                        gateway_admin::ports::store::PLUGIN_TASK_BINDING,
                        "private task binding",
                    )
                } else {
                    unavailable("client key delete")
                }))
            })
            .collect())
    }
}

struct UnusedStore {
    observations: Arc<Mutex<MemoryObservations>>,
    usage_records: Arc<Mutex<Vec<UsageListRecord>>>,
    usage_detail: Arc<Mutex<Option<UsageDetail>>>,
    diagnostics: Arc<Mutex<DiagnosticsObservation>>,
    ops_errors: Arc<Mutex<Vec<OpsError>>>,
    dashboard_observation: Arc<Mutex<Option<DashboardObservation>>>,
    dashboard_summary_range: Arc<Mutex<Option<TimeRange>>>,
    account: Arc<Mutex<Option<AccountPageItem>>>,
    account_update: Arc<Mutex<Option<(UpdateAccount, MutationContext)>>>,
    account_usage: Arc<Mutex<Vec<AccountUsage>>>,
}

struct UnusedClientKeyVerifier;

impl ClientKeyVerifier for UnusedClientKeyVerifier {
    fn verify_client_key(&self, _: &str) -> Result<ClientApiKeyId, ClientAuthenticationError> {
        Err(ClientAuthenticationError::InvalidKey)
    }
}

#[async_trait]
impl AccountStore for UnusedStore {
    async fn load_account_record(
        &self,
        _: &gateway_core::account::ProviderAccountId,
    ) -> AdminStoreResult<Option<gateway_admin::model::accounts::AccountRecord>> {
        Err(unavailable("account"))
    }

    async fn account_exists(&self, id: &str) -> AdminStoreResult<bool> {
        Ok(self
            .account
            .lock()
            .expect("account")
            .as_ref()
            .is_some_and(|account| account.account.id == id))
    }

    async fn list_plugin_accounts(
        &self,
        _: gateway_admin::model::provider_credentials::PluginAccountListQuery,
    ) -> AdminStoreResult<gateway_admin::model::provider_credentials::PluginAccountPage> {
        Err(unavailable("plugin account list"))
    }

    async fn list_accounts(
        &self,
        _: AccountListQuery,
        _: gateway_admin::ports::store::AccountListContext<'_>,
    ) -> AdminStoreResult<AccountPage> {
        if let Some(account) = self.account.lock().expect("account").as_ref() {
            let status = account.projection.status;
            return Ok(AccountPage {
                config_revision: Revision::new(1).unwrap(),
                items: vec![account.clone()],
                total: 1,
                summary: gateway_admin::model::accounts::AccountSummary {
                    total: 1,
                    normal: u64::from(status == gateway_core::account::AccountStatus::Normal),
                    quota_paused: u64::from(
                        status == gateway_core::account::AccountStatus::QuotaPaused,
                    ),
                    quota_exhausted: u64::from(
                        status == gateway_core::account::AccountStatus::QuotaExhausted,
                    ),
                    rate_limited: u64::from(
                        status == gateway_core::account::AccountStatus::RateLimited,
                    ),
                    disabled: u64::from(status == gateway_core::account::AccountStatus::Disabled),
                    error: u64::from(status == gateway_core::account::AccountStatus::Error),
                },
            });
        }
        Err(unavailable("account list"))
    }

    async fn load_account(
        &self,
        id: &str,
        _: AccountRuntimeSnapshot,
    ) -> AdminStoreResult<Option<AccountPageItem>> {
        if let Some(account) = self.account.lock().expect("account").as_ref() {
            return Ok((account.account.id == id).then(|| account.clone()));
        }
        Err(unavailable("account"))
    }

    async fn load_account_usage(
        &self,
        _: TimeRange,
        account_ids: &[String],
    ) -> AdminStoreResult<Vec<AccountUsage>> {
        if self.account.lock().expect("account").is_some() {
            return Ok(self
                .account_usage
                .lock()
                .expect("account usage")
                .iter()
                .filter(|usage| account_ids.contains(&usage.account_id))
                .cloned()
                .collect());
        }
        Err(unavailable("account usage"))
    }

    async fn load_account_usage_by_windows(
        &self,
        windows: &[AccountUsageWindowQuery],
    ) -> AdminStoreResult<Vec<AccountUsageWindowResult>> {
        if self.account.lock().expect("account").is_some() {
            let usage = self.account_usage.lock().expect("account usage");
            return Ok(windows
                .iter()
                .filter_map(|window| {
                    usage
                        .iter()
                        .find(|usage| usage.account_id == window.account_id)
                        .map(|usage| AccountUsageWindowResult {
                            account_id: window.account_id.clone(),
                            key: window.key.clone(),
                            usage: usage.clone(),
                        })
                })
                .collect());
        }
        Err(unavailable("account quota window usage"))
    }

    async fn quota_documents(
        &self,
        _: &gateway_core::account::ProviderAccountId,
        _: &gateway_core::routing::ProviderKind,
        _: chrono::DateTime<chrono::Utc>,
        _: gateway_admin::model::observability::TimeRange,
        _: Option<&gateway_admin::model::quota_history::QuotaHistoryCursor>,
    ) -> AdminStoreResult<gateway_admin::model::quota_history::QuotaDocumentPage> {
        unreachable!("测试不读取历史额度文档")
    }

    async fn load_quota_forecast_history(
        &self,
        _: &AccountUsageWindowQuery,
    ) -> AdminStoreResult<gateway_admin::model::quota_forecast::QuotaForecastHistory> {
        Err(unavailable("quota forecast history"))
    }

    async fn credential_details(
        &self,
        _: &ProviderKind,
        _: &ProviderAccountId,
    ) -> AdminStoreResult<Option<CredentialDetails>> {
        Err(unavailable("credential"))
    }

    async fn credential_details_by_id(
        &self,
        _: &ProviderAccountId,
    ) -> AdminStoreResult<Option<CredentialDetails>> {
        Err(unavailable("plugin credential"))
    }

    async fn builtin_account_identities(
        &self,
        ids: &[ProviderAccountId],
    ) -> AdminStoreResult<BTreeMap<String, BuiltinAccountIdentity>> {
        Ok(ids
            .iter()
            .filter(|id| id.as_str() == "acct_b")
            .map(|id| {
                (
                    id.as_str().to_owned(),
                    BuiltinAccountIdentity {
                        provider_kind: ProviderKind::new("openai").unwrap(),
                        authentication_kind: "api_key".into(),
                    },
                )
            })
            .collect())
    }

    async fn load_credentials_for_export(
        &self,
        _: &ProviderKind,
        _: &[(ProviderAccountId, String)],
    ) -> AdminStoreResult<Vec<ProviderExportCredentialInput>> {
        Err(unavailable("credential export"))
    }

    async fn load_credential_for_plugin(
        &self,
        _: &ProviderAccountId,
    ) -> AdminStoreResult<Option<ProviderExportCredentialInput>> {
        Err(unavailable("plugin credential export"))
    }

    async fn commit_credential_import(
        &self,
        _: CredentialImportCommit,
        _: &MutationContext,
    ) -> AdminStoreResult<CredentialImportResult> {
        Err(unavailable("credential import"))
    }

    async fn authorization_receipt(
        &self,
        _: &gateway_admin::model::provider_credentials::AuthorizationReceiptKey,
    ) -> AdminStoreResult<
        Option<gateway_admin::model::provider_credentials::CredentialMutationResult>,
    > {
        Ok(None)
    }

    async fn commit_authorization(
        &self,
        _: AuthorizationCommit,
        _: &MutationContext,
    ) -> AdminStoreResult<gateway_admin::model::provider_credentials::AuthorizationCommitResult>
    {
        Err(unavailable("authorization"))
    }

    async fn commit_credential_rotation(
        &self,
        _: CredentialRotationCommit,
        _: &MutationContext,
    ) -> AdminStoreResult<CredentialMutationResult> {
        Err(unavailable("credential rotation"))
    }

    async fn commit_credential_refresh(
        &self,
        _: CredentialRotationCommit,
        _: &MutationContext,
    ) -> AdminStoreResult<CredentialMutationResult> {
        Err(unavailable("credential refresh"))
    }

    async fn update_account(
        &self,
        command: UpdateAccount,
        context: &MutationContext,
    ) -> AdminStoreResult<AccountUpdateResult> {
        if !self.account_exists(&command.account_id).await? {
            return Err(unavailable("account enabled"));
        }
        let account_id = ProviderAccountId::new(command.account_id.clone()).unwrap();
        *self.account_update.lock().unwrap() = Some((command, context.clone()));
        Ok(AccountUpdateResult {
            account_id,
            config_revision: Revision::new(2).unwrap(),
        })
    }

    async fn recover_account(
        &self,
        _: &ProviderAccountId,
        _: &MutationContext,
    ) -> AdminStoreResult<AccountUpdateResult> {
        Err(unavailable("account recovery"))
    }

    async fn batch_update_accounts(
        &self,
        _: BatchUpdateAccounts,
        _: gateway_admin::model::accounts::PreparedQuotaPauses,
        _: &MutationContext,
    ) -> AdminStoreResult<AccountsUpdateResult> {
        Err(unavailable("account batch update"))
    }

    async fn delete_accounts(
        &self,
        _: DeleteAccounts,
        _: &MutationContext,
    ) -> AdminStoreResult<Revision> {
        Err(unavailable("account delete"))
    }

    async fn record_credential_export(
        &self,
        _: &[ProviderAccountId],
        _: &MutationContext,
    ) -> AdminStoreResult<()> {
        Err(unavailable("credential export audit"))
    }
}

#[async_trait]
impl AccountRuntimeStore for UnusedStore {
    async fn account_concurrency(
        &self,
        account_id: &str,
        offset: u64,
        limit: u32,
    ) -> AdminStoreResult<gateway_admin::model::accounts::AccountConcurrencyPage> {
        use gateway_admin::model::accounts::{AccountConcurrencyEntry, AccountConcurrencyPage};
        assert_eq!(account_id, "acct_cooldown");
        assert_eq!((offset, limit), (20, 20));
        let now = "2026-10-17T00:00:00Z".parse::<DateTime<Utc>>().unwrap();
        Ok(AccountConcurrencyPage {
            total: 21,
            observed_at: now,
            entries: vec![AccountConcurrencyEntry {
                lease_id: "lease_current".into(),
                request_id: Some("req_current".into()),
                client_key_id: Some("key_fixture".into()),
                client_key_name: Some("测试 Key".into()),
                model: Some("gpt-5.4".into()),
                client_ip: Some("2001:db8::376".into()),
                started_at: Some(now - chrono::Duration::seconds(15)),
                acquired_at: Some(now - chrono::Duration::seconds(5)),
            }],
        })
    }

    async fn active_rate_limits(&self) -> AdminStoreResult<AccountRuntimeSnapshot> {
        Ok(AccountRuntimeSnapshot {
            model_cooldowns: BTreeMap::new(),
            cooldown: BTreeMap::new(),
            protection_rules: BTreeMap::new(),
            in_flight: Some(BTreeMap::new()),
        })
    }

    async fn account_runtime(&self, _: &[String]) -> AdminStoreResult<AccountRuntimeSnapshot> {
        Ok(AccountRuntimeSnapshot {
            model_cooldowns: BTreeMap::new(),
            cooldown: BTreeMap::new(),
            protection_rules: BTreeMap::new(),
            in_flight: Some(BTreeMap::new()),
        })
    }

    async fn active_freezes(
        &self,
    ) -> AdminStoreResult<BTreeMap<String, gateway_admin::model::accounts::AccountFreeze>> {
        Ok(BTreeMap::new())
    }

    async fn finish_freeze(
        &self,
        _account_id: &str,
        _expected: &gateway_admin::model::accounts::AccountFreeze,
        _postpone_until: Option<DateTime<Utc>>,
    ) -> AdminStoreResult<bool> {
        Ok(false)
    }
}

#[async_trait]
impl ObservabilityStore for UnusedStore {
    async fn diagnostic_errors(
        &self,
        target: &gateway_admin::model::diagnostics::DiagnosticTarget,
        limit: u16,
    ) -> AdminStoreResult<Vec<gateway_admin::model::observability::OpsError>> {
        let errors = self.ops_errors.lock().expect("ops errors");
        Ok(errors
            .iter()
            .filter(|error| match target {
                gateway_admin::model::diagnostics::DiagnosticTarget::Request(id) => {
                    error.request_id.as_ref() == Some(id)
                }
                gateway_admin::model::diagnostics::DiagnosticTarget::Operation(id) => {
                    &error.event_id == id && error.source == "ops_event"
                }
            })
            .take(usize::from(limit))
            .cloned()
            .collect())
    }

    fn query_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(10)
    }

    async fn dashboard_summary(
        &self,
        query: DashboardQuery,
        _: DateTime<Utc>,
    ) -> AdminStoreResult<DashboardObservation> {
        *self
            .dashboard_summary_range
            .lock()
            .expect("dashboard summary range") = Some(query.range);
        self.dashboard_observation
            .lock()
            .expect("dashboard observation")
            .clone()
            .ok_or_else(|| unavailable("dashboard"))
    }

    async fn dashboard_trend(
        &self,
        _: TimeRange,
        _: Granularity,
    ) -> AdminStoreResult<Vec<RequestMetricPoint>> {
        Err(unavailable("dashboard trend"))
    }

    async fn client_key_statistics(
        &self,
        _: TimeRange,
        _: &gateway_core::policy::ClientApiKeyId,
        _: gateway_admin::model::observability::KeyUsageMetric,
    ) -> AdminStoreResult<gateway_admin::model::observability::KeyStatisticsOverview> {
        Ok(Default::default())
    }

    async fn client_key_models(
        &self,
        _: TimeRange,
        _: &gateway_core::policy::ClientApiKeyId,
    ) -> AdminStoreResult<Vec<gateway_admin::model::observability::KeyModelRow>> {
        Ok(Default::default())
    }

    async fn usage_trend(
        &self,
        range: TimeRange,
        filter: UsageFilter,
        _: Granularity,
    ) -> AdminStoreResult<Vec<RequestMetricPoint>> {
        let mut data = self.observations.lock().expect("observations");
        data.trends.push((range, filter));
        data.trend.clone().ok_or_else(|| unavailable("usage trend"))
    }

    async fn analytics_cache_generation(&self) -> AdminStoreResult<u64> {
        Ok(self
            .observations
            .lock()
            .expect("observations")
            .summary
            .as_ref()
            .map_or(0, |summary| summary.analytics.generation))
    }

    async fn usage_insights_observation(
        &self,
        range: TimeRange,
        filter: UsageFilter,
        _: Granularity,
        include_concurrency: bool,
    ) -> AdminStoreResult<gateway_admin::model::observability::UsageInsightsObservation> {
        let mut data = self.observations.lock().expect("observations");
        data.concurrency_selections.push(include_concurrency);
        data.summaries.push((range, filter.clone()));
        data.trends.push((range, filter));
        Ok(
            gateway_admin::model::observability::UsageInsightsObservation {
                overview: data
                    .summary
                    .clone()
                    .map(|summary| UsageOverview { range, ..summary })
                    .ok_or_else(|| unavailable("usage summary"))?,
                trend: data
                    .trend
                    .clone()
                    .ok_or_else(|| unavailable("usage trend"))?,
                costs: Vec::new(),
                concurrency: if include_concurrency {
                    data.concurrency.clone()
                } else {
                    Vec::new()
                },
            },
        )
    }

    async fn usage_metric_observation(
        &self,
        range: gateway_admin::model::observability::TimeRange,
        filter: gateway_admin::model::observability::UsageFilter,
        granularity: gateway_admin::model::observability::Granularity,
        metric: gateway_admin::model::observability::UsageInsightMetric,
    ) -> AdminStoreResult<gateway_admin::model::observability::UsageInsightsObservation> {
        self.usage_insights_observation(
            range,
            filter,
            granularity,
            metric == gateway_admin::model::observability::UsageInsightMetric::Load,
        )
        .await
    }

    async fn list_usage_records(&self, query: UsageQuery) -> AdminStoreResult<UsagePage> {
        self.observations
            .lock()
            .expect("observations")
            .records
            .push(query.clone());
        let items = self.usage_records.lock().expect("usage records").clone();
        Ok(UsagePage {
            current_page: query.current_page,
            page_size: query.page_size.get(),
            total: items.len() as u64,
            items,
        })
    }

    async fn usage_record_detail(&self, request_id: &str) -> AdminStoreResult<UsageDetail> {
        self.usage_detail
            .lock()
            .expect("usage detail")
            .clone()
            .filter(|detail| detail.request.id == request_id)
            .ok_or_else(|| unavailable("usage detail"))
    }

    async fn usage_summary(
        &self,
        range: TimeRange,
        filter: UsageFilter,
    ) -> AdminStoreResult<UsageSummaryObservation> {
        let mut data = self.observations.lock().expect("observations");
        data.summaries.push((range, filter));
        data.summary
            .clone()
            .map(|summary| UsageSummaryObservation {
                range,
                analytics: summary.analytics,
                requests: (&summary.requests).into(),
                attempts: summary.attempts,
            })
            .ok_or_else(|| unavailable("usage summary"))
    }

    async fn usage_diagnostics(
        &self,
        _: TimeRange,
        _: UsageFilter,
        _: DiagnosticDimension,
        _: u16,
    ) -> AdminStoreResult<DiagnosticsObservation> {
        Ok(self.diagnostics.lock().expect("diagnostics").clone())
    }

    async fn list_ops_errors(&self, query: OpsErrorQuery) -> AdminStoreResult<OpsErrorPage> {
        self.observations
            .lock()
            .expect("observations")
            .errors
            .push(query.clone());
        let items = self.ops_errors.lock().expect("ops errors").clone();
        Ok(OpsErrorPage {
            current_page: query.current_page,
            page_size: query.page_size.get(),
            total: items.len() as u64,
            items,
        })
    }
}

struct UnusedProvider {
    kind: ProviderKind,
    error: Arc<Mutex<Option<ProviderAdminError>>>,
    quota: Arc<Mutex<Option<ProviderQuota>>>,
    quota_gate: Arc<Mutex<Option<Arc<ProviderQuotaGate>>>>,
    models: Arc<Mutex<Option<ProviderModels>>>,
}

impl UnusedProvider {
    fn new(
        kind: &str,
        error: Arc<Mutex<Option<ProviderAdminError>>>,
        quota: Arc<Mutex<Option<ProviderQuota>>>,
        quota_gate: Arc<Mutex<Option<Arc<ProviderQuotaGate>>>>,
        models: Arc<Mutex<Option<ProviderModels>>>,
    ) -> Self {
        Self {
            kind: ProviderKind::new(kind).expect("provider kind"),
            error,
            quota,
            quota_gate,
            models,
        }
    }
}

#[async_trait]
impl ProviderAdmin for UnusedProvider {
    fn compare_replay(
        &self,
        before: &gateway_admin::model::observability::ReplayAttempt,
        first: &gateway_admin::model::observability::ReplayAttempt,
    ) -> gateway_admin::model::observability::ReplayComparison {
        use gateway_admin::model::observability::{ReplayComparison, ReplayHistory};
        assert_eq!(before.provider_kind, self.kind);
        assert_eq!(first.provider_kind, self.kind);
        ReplayComparison {
            cache_key_equal: Some(
                before.unique_event("test.evidence").unwrap()
                    == first.unique_event("test.evidence").unwrap(),
            ),
            history: Some(ReplayHistory::ToolResult),
        }
    }

    fn plan_type_display(&self, plan_type: &str) -> Option<String> {
        if self.kind.as_str() == "antigravity" {
            return None;
        }
        Some(
            match plan_type {
                "free" => "Free",
                "plus" => "Plus",
                "pro" => "Pro",
                "edu_pro" => "EduPro",
                "supergrok_plus" => "SupergrokPlus",
                other => other,
            }
            .to_owned(),
        )
    }

    fn account_usage_lookback(
        &self,
    ) -> gateway_admin::model::provider_credentials::AccountUsageLookback {
        use gateway_admin::model::provider_credentials::AccountUsageLookback;
        match self.kind.as_str() {
            "antigravity" => AccountUsageLookback::RecentWeek,
            _ => AccountUsageLookback::RollingDay,
        }
    }

    fn account_capabilities(
        &self,
        _: &ProviderAccountId,
        authentication_kind: &str,
    ) -> gateway_admin::model::accounts::ProviderAccountCapabilities {
        let oauth = authentication_kind == "oauth";
        gateway_admin::model::accounts::ProviderAccountCapabilities {
            credential_export: true,
            quota: oauth,
            quota_refresh: oauth,
            quota_forecast: oauth && matches!(self.kind.as_str(), "openai" | "xai"),
            ..Default::default()
        }
    }

    fn is_direct_account(&self, authentication_kind: &str) -> bool {
        authentication_kind == "oauth"
    }

    fn peer_model_eligible(
        &self,
        _: &gateway_admin::model::accounts::AccountRecord,
        _: &str,
    ) -> Option<bool> {
        Some(true)
    }

    fn peer_authentication_kinds(&self) -> &[&str] {
        &["api_key"]
    }

    fn pricing_catalog(&self) -> gateway_admin::model::pricing::ProviderPricingCatalog {
        serde_json::from_value(serde_json::json!({
            "builtin-model": {
                "multiplierBps": 10000,
                "bands": {"standard": {"input": "1", "output": "2", "cacheRead": "0", "cacheWrite": "1"}}
            }
        })).unwrap()
    }

    fn provider_kind(&self) -> &ProviderKind {
        &self.kind
    }

    async fn account_unavailable(&self, _: &ProviderAccountId) {}

    async fn connection_test_operation(
        &self,
        _: &gateway_core::routing::UpstreamModelId,
        _: &str,
    ) -> Result<gateway_core::operation::Operation, ProviderAdminError> {
        Err(unsupported_provider())
    }

    fn dashboard_wire_profile(
        &self,
    ) -> Option<gateway_admin::model::observability::DashboardWireProfile> {
        None
    }

    fn calculated_billing(
        &self,
        _: &gateway_admin::model::observability::ProviderBillingInput,
    ) -> Result<
        Option<gateway_admin::model::observability::CalculatedBillingBreakdown>,
        ProviderAdminError,
    > {
        Ok(None)
    }

    async fn prepare_import(
        &self,
        _: PrepareCredentialImport,
    ) -> Result<PreparedCredentialImport, ProviderAdminError> {
        Err(self
            .error
            .lock()
            .expect("provider error")
            .clone()
            .unwrap_or_else(unsupported_provider))
    }

    async fn start_authorization(
        &self,
        _: gateway_admin::model::provider_credentials::PendingAuthorizationMutation,
    ) -> Result<AuthorizationStarted, ProviderAdminError> {
        Err(unsupported_provider())
    }

    async fn complete_authorization(
        &self,
        _: CompleteAuthorization,
    ) -> Result<PreparedAuthorizationCommit, ProviderAdminError> {
        Err(unsupported_provider())
    }

    async fn prepare_rotation(
        &self,
        _: PrepareCredentialRotation,
    ) -> Result<PreparedCredentialRotation, ProviderAdminError> {
        Err(unsupported_provider())
    }

    async fn prepare_refresh(
        &self,
        _: PrepareCredentialRefresh,
    ) -> Result<PreparedCredentialRotation, ProviderAdminError> {
        Err(self
            .error
            .lock()
            .expect("provider error")
            .clone()
            .unwrap_or_else(unsupported_provider))
    }

    async fn quota(
        &self,
        _: gateway_admin::model::provider_credentials::ProviderQuotaRequest,
    ) -> Result<ProviderQuota, ProviderAdminError> {
        let gate = self.quota_gate.lock().unwrap().clone();
        if let Some(gate) = gate {
            gate.entered.add_permits(1);
            gate.release.acquire().await.unwrap().forget();
        }
        if let Some(quota) = self.quota.lock().expect("provider quota").clone() {
            return Ok(quota);
        }
        Err(self
            .error
            .lock()
            .expect("provider error")
            .clone()
            .unwrap_or_else(unsupported_provider))
    }

    async fn models(
        &self,
        _: &ProviderAccountId,
        _: bool,
    ) -> Result<ProviderModels, ProviderAdminError> {
        self.models
            .lock()
            .expect("provider models")
            .clone()
            .ok_or_else(unsupported_provider)
    }

    async fn export_credentials(
        &self,
        _: Vec<ProviderExportCredentialInput>,
    ) -> Result<ProviderExport, ProviderAdminError> {
        Err(unsupported_provider())
    }
}

struct NoopSnapshot;

impl SnapshotControl for NoopSnapshot {
    fn publish_committed(&self, _: ConfigRevision) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

struct NoopProbe;

impl AccountProbe for NoopProbe {
    fn probe(
        &self,
        _: AccountProbeRequest,
        _: Option<Arc<gateway_core::routing::RuntimeSnapshot>>,
    ) -> BoxFuture<'_, Result<AccountProbeResult, AccountProbeError>> {
        Box::pin(async { panic!("unused account probe") })
    }
}

struct UnusedSystem;

#[async_trait::async_trait]
impl gateway_admin::ports::store::MigrationStore for UnusedSystem {
    async fn preflight(
        &self,
        _: &str,
        _: &[u8],
    ) -> gateway_admin::ports::store::AdminStoreResult<
        gateway_admin::ports::store::MigrationReadiness,
    > {
        unreachable!()
    }
}

#[async_trait]
impl SystemOperations for UnusedSystem {
    async fn version(&self) -> Result<SystemVersion, SystemOperationError> {
        Err(unavailable_system())
    }

    async fn update_detail(
        &self,
        _: gateway_admin::model::system::SystemUpdateCheck,
        _: Option<gateway_admin::model::system::SystemUpdateChannel>,
    ) -> Result<SystemUpdateDetail, SystemOperationError> {
        Err(unavailable_system())
    }

    fn update_events(&self) -> SystemUpdateEventStream {
        Box::pin(futures::stream::empty())
    }

    async fn perform_update(
        &self,
        _: Option<String>,
        _: Option<gateway_admin::model::system::SystemUpdateChannel>,
        _: Arc<dyn gateway_admin::ports::system::SystemUpdatePreflight>,
    ) -> Result<SystemOperationAccepted, SystemOperationError> {
        Err(unavailable_system())
    }

    async fn update_status(&self) -> Result<SystemUpdateStatus, SystemOperationError> {
        Err(unavailable_system())
    }

    async fn rollback(
        &self,
        _: Arc<dyn gateway_admin::ports::system::SystemUpdatePreflight>,
    ) -> Result<SystemOperationAccepted, SystemOperationError> {
        Err(unavailable_system())
    }

    async fn restart(
        &self,
        _preflight: Arc<dyn gateway_admin::ports::system::SystemRestartPreflight>,
    ) -> Result<SystemOperationAccepted, SystemOperationError> {
        Err(unavailable_system())
    }
}

fn test_runtime_settings() -> RuntimeSettings {
    let mappings: ModelMappings = BTreeMap::from([
        (
            PublicModelId::new("coding-default").expect("public model"),
            UpstreamModelId::new("gpt-5.4").expect("upstream model"),
        ),
        (
            PublicModelId::new("grok-latest").expect("public model"),
            UpstreamModelId::new("grok-4.5").expect("upstream model"),
        ),
    ]);
    RuntimeSettings {
        request_profiles: Default::default(),
        config_revision: Revision::new(7).expect("revision"),
        model_mappings: mappings,
        rotation_strategy: RotationStrategy::Smart,
        updated_at: Utc::now(),
        values: gateway_admin::model::settings::RuntimeSettingsValues {
            provider_settings: Default::default(),
            openai_websocket_pool: Default::default(),
            openai_request_settings: Default::default(),
            codex_privacy_policy: Default::default(),
            request_location_enabled: false,
            request_location: Default::default(),
            refresh_margin_seconds: 3_600,
            refresh_concurrency: 2,
            max_concurrent_per_account: 3,
            max_rpm_per_account: 0,
            max_waiting_per_key: 0,
            max_waiting_per_account: 0,
            key_queue_timeout_seconds: 30,
            account_queue_timeout_seconds: 30,
            switch_account_on_queue_failure: false,
            max_same_account_retries: 3,
            max_retry_after_seconds: 240,
            overload_wait_action: gateway_core::settings::OverloadWaitAction::SwitchAccount,
            overload_retry_delays_seconds: vec![30, 60, 120],
            openai_guardian_reserved_concurrency: 0,
            account_affinity: gateway_core::account::AccountAffinity::Strict,
            migrate_session_on_account_loss: true,
            max_account_rotations: 3,
            session_affinity_ttl_hours: 24,
            responses_max_decompressed_body_bytes: 64 * 1024 * 1024,
            smart_scheduling: gateway_core::account::SmartSchedulingConfig::default(),
            quota_reset_window_weights: gateway_core::account::QuotaResetConfig::default(),
            require_codex_client: false,
            min_codex_desktop_version: None,
            min_codex_cli_version: None,
            usage_retention_days: 31,
            ops_event_retention_days: 30,
            audit_retention_days: 90,
            prompt_rewrite_rules: Vec::new(),
            session_error_protection: Default::default(),
            account_error_protection: Default::default(),
            account_warmup_enabled: false,
            account_warmup_cron: "0 8 * * *".to_owned(),
            account_warmup_model: None,
            reset_credit_lead_minutes: 10,
            reset_credit_on_low_weekly_quota: false,
            reset_credit_also_on_expiry: false,
            reset_credit_max_weekly_remaining_percent: None,
        },
    }
}

fn next_revision(revision: Revision) -> Revision {
    Revision::new(revision.get().saturating_add(1)).expect("next revision")
}

fn account_summary(available: u64, limited: u64, total: u64) -> AccountGroupAccountSummary {
    AccountGroupAccountSummary {
        available,
        limited,
        total,
    }
}

fn group_color(value: &str) -> AccountGroupColor {
    AccountGroupColor::parse(value).expect("group color")
}

fn capacity(used_slots: Option<u64>, total_slots: u64) -> AccountGroupCapacity {
    AccountGroupCapacity {
        used_slots,
        total_slots: Some(total_slots),
    }
}

fn usage(today_usd: &str, retained_total_usd: &str) -> AccountGroupUsage {
    AccountGroupUsage {
        today_usd: today_usd.parse::<DecimalAmount>().expect("today cost"),
        retained_total_usd: retained_total_usd
            .parse::<DecimalAmount>()
            .expect("retained total cost"),
    }
}

fn unavailable(resource: &'static str) -> AdminStoreError {
    AdminStoreError::new(
        AdminStoreErrorKind::Unavailable,
        resource,
        "unused test port",
    )
    .with_source(std::io::Error::other("PRIVATE_ADMIN_NATIVE_CAUSE"))
}

fn not_found(resource: &'static str) -> AdminStoreError {
    AdminStoreError::new(AdminStoreErrorKind::NotFound, resource, "not found")
}

fn unsupported_provider() -> ProviderAdminError {
    ProviderAdminError::new(ProviderAdminErrorKind::Unsupported)
}

fn unavailable_system() -> SystemOperationError {
    SystemOperationError::new(SystemOperationErrorKind::Internal, "unused test operation")
}

#[async_trait]
impl gateway_admin::ports::reset_credit_automation::ResetCreditAutomationStore for UnusedStore {
    async fn try_lock_reset_credit(
        &self,
        _: &str,
    ) -> AdminStoreResult<
        Option<Box<dyn gateway_admin::ports::reset_credit_automation::ResetCreditGuard>>,
    > {
        Ok(None)
    }

    async fn reset_credit_automation(
        &self,
        _: &str,
    ) -> AdminStoreResult<
        Option<gateway_admin::model::reset_credit_automation::ResetCreditAutomation>,
    > {
        Ok(None)
    }
    async fn due_reset_credit_automations(
        &self,
        _: chrono::DateTime<chrono::Utc>,
        _: u32,
    ) -> AdminStoreResult<Vec<String>> {
        Ok(Vec::new())
    }
    async fn save_reset_credit_automation(
        &self,
        _: &gateway_admin::model::reset_credit_automation::ResetCreditAutomation,
        _: Option<&gateway_admin::model::MutationContext>,
    ) -> AdminStoreResult<u64> {
        Err(unavailable("reset-credit automation"))
    }
}

#[async_trait::async_trait]
impl gateway_admin::ports::account_schedules::AccountScheduleStore for UnusedStore {
    async fn query(
        &self,
        _: &gateway_admin::model::account_schedules::ScheduleQuery,
    ) -> AdminStoreResult<gateway_admin::model::account_schedules::ScheduleList> {
        unreachable!()
    }
    async fn save(
        &self,
        _: gateway_admin::model::account_schedules::ScheduleChange,
        _: &gateway_admin::model::MutationContext,
    ) -> AdminStoreResult<gateway_admin::model::Revision> {
        unreachable!()
    }
}

#[derive(Default)]
struct ImportProgress {
    tasks: std::sync::Mutex<Vec<gateway_admin::ports::import_tasks::ImportTaskRecord>>,
    clock: std::sync::OnceLock<(tokio::time::Instant, chrono::DateTime<chrono::Utc>)>,
}

impl gateway_admin::ports::import_tasks::ImportTaskStore for ImportProgress {
    fn transact<'a>(
        &'a self,
        _: gateway_admin::ports::import_tasks::ImportTaskScope,
        edit: &'a mut gateway_admin::ports::import_tasks::ImportTaskEdit<'_>,
    ) -> futures::future::BoxFuture<'a, Result<(), gateway_admin::model::AdminError>> {
        Box::pin(async move {
            let (start, utc) = self
                .clock
                .get_or_init(|| (tokio::time::Instant::now(), chrono::Utc::now()));
            let now = *utc + chrono::Duration::from_std(start.elapsed()).unwrap();
            let mut tasks = self.tasks.lock().unwrap();
            tasks.retain(|task| {
                task.finished_at
                    .is_none_or(|end| end + chrono::Duration::hours(1) > now)
            });
            edit(&mut tasks, now)
        })
    }
}

#[async_trait::async_trait]
impl gateway_admin::ports::store::QueueStore for UnusedStore {
    async fn accounts(
        &self,
        ids: &[gateway_core::account::ProviderAccountId],
        pool: gateway_core::provider_ports::ProviderConcurrencyPool,
    ) -> Vec<gateway_admin::model::observability::QueueCounts> {
        let waiting = match pool {
            gateway_core::provider_ports::ProviderConcurrencyPool::Shared => Some(2),
            gateway_core::provider_ports::ProviderConcurrencyPool::Reserved => Some(0),
        };
        vec![
            gateway_admin::model::observability::QueueCounts {
                waiting,
                in_flight: None
            };
            ids.len()
        ]
    }

    async fn keys(
        &self,
        ids: &[gateway_core::policy::ClientApiKeyId],
    ) -> Vec<gateway_admin::model::observability::QueueCounts> {
        vec![
            gateway_admin::model::observability::QueueCounts {
                waiting: Some(1),
                in_flight: Some(4)
            };
            ids.len()
        ]
    }
}
