//! 共享内存账号、目录、租约与原生请求上下文

mod ports;
pub(crate) mod profile;

use crate::{
    credential::catalog::CatalogService,
    credential::{CredentialService, local_oauth},
    profile::ReleaseService,
    provider::AntigravityProvider,
};
use futures::future::BoxFuture;
use gateway_core::{
    account::{
        AccountCatalogObservation, AccountSelectionPolicy, CredentialRevision, CredentialState,
        LoadedCredential, OpaqueProviderData, PlaintextCredential, ProviderAccount,
        ProviderAccountId, QuotaState, RotationStrategy,
    },
    engine::{
        AccountAttemptContext, AttemptContext, ModelRequestId, RequestAttemptContext,
        probe::AccountProbeTarget, provider::ProviderRequest,
    },
    lifecycle::CancellationToken,
    operation::{GenerateRequest, Operation, ProtocolPayload},
    policy::ClientApiKeyId,
    provider_ports::{ProviderLeaseGuard, ProviderStoreError, ProviderStorePorts},
    routing::{
        ClientRoutingScope, ConfigRevision, FrozenAccountScope, ModelCapabilities, ProviderKind,
        ProviderModel, PublicModelId, RoutingContext, RuntimeAccount, RuntimeAccountDirectory,
        RuntimeSnapshot, UpstreamModelId,
    },
    settings::SettingsValues,
};
use gateway_protocol::genai::GENAI_PROTOCOL;
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU32,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime},
};

const PRIMARY_ACCOUNT: &str = "acct_fixture";

pub(crate) struct MemoryPorts {
    pub(crate) bindings: Mutex<
        BTreeMap<
            gateway_core::provider_ports::ProviderSessionAffinityKey,
            (
                gateway_core::provider_ports::ProviderSessionBinding,
                Duration,
            ),
        >,
    >,
    pub(crate) blocked_account: Arc<Mutex<Option<ProviderAccountId>>>,
    pub(crate) platform_settings: Mutex<Option<OpaqueProviderData>>,
    pub(crate) warmup_claimed: std::sync::atomic::AtomicBool,
    pub(crate) background_refresh: std::sync::atomic::AtomicBool,
    pub(crate) reject_next_claim: std::sync::atomic::AtomicBool,
    pub(crate) claims: AtomicUsize,
    pub(crate) scheduling_reads: AtomicUsize,
    pub(crate) lease_attempts: Mutex<Vec<ProviderAccountId>>,
    pub(crate) quota_writes: AtomicUsize,
    pub(crate) assignment_cursors: Mutex<BTreeMap<ClientApiKeyId, u64>>,
    pub(crate) admission_barrier: Mutex<Option<Arc<tokio::sync::Barrier>>>,
    pub(crate) request_profile: Mutex<Option<OpaqueProviderData>>,
    accounts: BTreeMap<ProviderAccountId, MemoryAccount>,
    refresh_leases: Arc<AtomicUsize>,
    pub(crate) cooldowns: Mutex<Vec<gateway_core::provider_ports::ProviderScopedCooldown>>,
    pub(crate) expired: std::sync::atomic::AtomicBool,
}

pub(crate) struct MemoryAccount {
    pub(crate) loaded: Mutex<LoadedCredential>,
    pub(crate) catalog: Mutex<Option<(AccountCatalogObservation, bytes::Bytes)>>,
    active_leases: Arc<AtomicUsize>,
    pub(crate) quota: Mutex<Option<gateway_core::account::QuotaObservation>>,
    pub(crate) warmup: Mutex<gateway_core::account::QuotaWarmupState>,
    pub(crate) model_generation: Mutex<Option<(String, SystemTime)>>,
    pub(crate) last_generation: Mutex<Option<SystemTime>>,
}

impl MemoryPorts {
    pub(crate) fn use_api_key(&self, base_url: &str) {
        let entry = self.primary();
        let mut loaded = entry.loaded.lock().unwrap();
        loaded.account = ProviderAccount::new(
            loaded.account.id().clone(),
            loaded.account.provider().clone(),
            "Relay".into(),
            None,
            "api_key".into(),
            loaded.account.revision(),
            None,
        )
        .with_account_facts(
            true,
            CredentialState::Ready,
            QuotaState::unknown(),
            None,
            None,
        );
        loaded.credential = PlaintextCredential::new(
            json!({
                "schema_version":2,"base_url":base_url,"api_key":"fixture-key"
            })
            .as_object()
            .unwrap()
            .clone(),
        );
        let mut catalog = entry.catalog.lock().unwrap();
        let (observation, body) = catalog.as_mut().unwrap();
        observation.etag = Some("genai_api_key_v1".into());
        observation.plan = None;
        *body = serde_json::to_vec(&json!({"models":{"fixture-model":{"name":"models/fixture-model","displayName":"Fixture Model","supportedGenerationMethods":["generateContent","countTokens"]}}})).unwrap().into();
    }

    pub(crate) fn primary(&self) -> &MemoryAccount {
        &self.accounts[&ProviderAccountId::new(PRIMARY_ACCOUNT).unwrap()]
    }

    pub(crate) fn active_leases(&self) -> usize {
        self.refresh_leases.load(Ordering::SeqCst)
            + self
                .accounts
                .values()
                .map(|account| account.active_leases.load(Ordering::SeqCst))
                .sum::<usize>()
    }

    pub(crate) fn account_scope(&self) -> Arc<FrozenAccountScope> {
        account_scope(self.accounts.keys().cloned())
    }
}

struct Lease(Arc<AtomicUsize>);
impl Drop for Lease {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}
impl ProviderLeaseGuard for Lease {
    fn release(self: Box<Self>) -> BoxFuture<'static, Result<(), ProviderStoreError>> {
        Box::pin(async move {
            drop(self);
            Ok(())
        })
    }
}

pub(crate) struct Fixture {
    pub(crate) provider: Arc<AntigravityProvider>,
    pub(crate) credentials: Arc<CredentialService>,
    pub(crate) catalog: Arc<CatalogService>,
    pub(crate) store: Arc<MemoryPorts>,
    pub(crate) feedback: Arc<gateway_core::account::AccountFeedbackStats>,
    pub(crate) quota: Arc<crate::credential::quota::QuotaService>,
}

impl MemoryPorts {
    pub(crate) fn ports(self: &Arc<Self>) -> ProviderStorePorts {
        ProviderStorePorts::new(
            self.clone(),
            self.clone(),
            self.clone(),
            self.clone(),
            self.clone(),
            profile::cache(),
            self.clone(),
            self.clone(),
            self.clone(),
            self.clone(),
            self.clone(),
        )
    }
}

impl Fixture {
    pub(crate) fn new(origin: &str) -> Self {
        Self::with_accounts(origin, &["fixture"])
    }

    pub(crate) fn with_two_accounts(origin: &str) -> Self {
        Self::with_accounts(origin, &["fixture", "standby"])
    }

    pub(crate) fn with_accounts(origin: &str, names: &[&str]) -> Self {
        let kind = ProviderKind::new("antigravity").unwrap();
        let oauth = Arc::new(local_oauth(origin));
        let accounts = names
            .iter()
            .map(|name| {
                let id = ProviderAccountId::new(format!("acct_{name}")).unwrap();
                let subject = format!("{name}-subject");
                let account = ProviderAccount::new(
                    id.clone(),
                    kind.clone(),
                    "Fixture".into(),
                    Some(subject.clone()),
                    "oauth".into(),
                    CredentialRevision::new(1).unwrap(),
                    Some(SystemTime::now() + Duration::from_secs(3600)),
                )
                .with_account_facts(
                    true,
                    CredentialState::Ready,
                    QuotaState::unknown(),
                    None,
                    None,
                );
                let account = account
                    .with_refresh_schedule(true, None)
                    .with_profile(None, None, Some(format!("{name}-tier")));
                let observation = AccountCatalogObservation {
                    account_id: id.clone(),
                    revision: account.revision(),
                    plan: Some(format!("{name}-tier")),
                    etag: Some(oauth.registration()),
                    observed_at: SystemTime::now(),
                };
                let material = json!({
                    "schema_version":2, "registration": oauth.registration(),
                    "subject": subject,
                    "access_token": format!("{name}-access"),
                    "refresh_token": format!("{name}-refresh"),
                    "scopes": ["fixture-resource"]
                });
                let catalog = json!({

                    "models": {"fixture-model": {"displayName": "Fixture Model","supportedGenerationMethods":["generateContent"]}}
                });
                (
                    id,
                    MemoryAccount {
                        loaded: Mutex::new(LoadedCredential {
                            account,
                            credential: PlaintextCredential::new(
                                material.as_object().unwrap().clone(),
                            ),
                        }),
                        catalog: Mutex::new(Some((
                            observation,
                            bytes::Bytes::from(serde_json::to_vec(&catalog).unwrap()),
                        ))),
                        active_leases: Arc::new(AtomicUsize::new(0)),
                        quota: Mutex::new(None),
                        model_generation: Default::default(),
                        warmup: Default::default(),
                        last_generation: Mutex::new(None),
                    },
                )
            })
            .collect();
        let store = Arc::new(MemoryPorts {
            bindings: Mutex::new(BTreeMap::new()),
            blocked_account: Default::default(),
            platform_settings: Default::default(),
            warmup_claimed: Default::default(),
            background_refresh: true.into(),
            reject_next_claim: Default::default(),
            claims: AtomicUsize::new(0),
            scheduling_reads: AtomicUsize::new(0),
            lease_attempts: Mutex::default(),
            quota_writes: AtomicUsize::new(0),
            assignment_cursors: Mutex::new(BTreeMap::new()),
            admission_barrier: Mutex::new(None),
            request_profile: Mutex::new(None),
            accounts,
            refresh_leases: Arc::new(AtomicUsize::new(0)),
            cooldowns: Mutex::new(Vec::new()),
            expired: Default::default(),
        });
        let ports = store.ports();
        let release =
            Arc::new(ReleaseService::new(ports.artifact_profiles(), std::env::temp_dir()).unwrap());
        let credentials = Arc::new(CredentialService::new(
            kind.clone(),
            &ports,
            oauth.clone(),
            release.clone(),
        ));
        let origin: url::Url = origin.parse().unwrap();
        let catalog = Arc::new(CatalogService::new(
            kind.clone(),
            store.clone(),
            credentials.clone(),
            oauth.registration(),
            origin.clone(),
        ));
        let quota = Arc::new(crate::credential::quota::QuotaService::new(
            kind.clone(),
            store.clone(),
            credentials.clone(),
            catalog.clone(),
            origin.clone(),
        ));
        let provider = Arc::new(AntigravityProvider::new(
            kind,
            &ports,
            credentials.clone(),
            catalog.clone(),
            quota.clone(),
            release,
            origin,
        ));
        Self {
            provider,
            credentials,
            catalog,
            store,
            feedback: ports.account_feedback(),
            quota,
        }
    }
}

pub(crate) fn account_scope(
    accounts: impl IntoIterator<Item = ProviderAccountId>,
) -> Arc<FrozenAccountScope> {
    let kind = ProviderKind::new("antigravity").unwrap();
    Arc::new(FrozenAccountScope::new(
        Arc::new(RuntimeAccountDirectory::new(
            accounts
                .into_iter()
                .map(|id| (id, RuntimeAccount::new(kind.clone(), BTreeSet::new())))
                .collect(),
        )),
        ClientRoutingScope::all_accounts(),
    ))
}

fn primary_scope() -> Arc<FrozenAccountScope> {
    account_scope([ProviderAccountId::new(PRIMARY_ACCOUNT).unwrap()])
}

pub(crate) fn request(stream: bool) -> ProviderRequest {
    model_request(stream, "fixture-model")
}

pub(crate) fn model_request(stream: bool, model_id: &str) -> ProviderRequest {
    let operation = Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object(
            GENAI_PROTOCOL,
            json!({"contents":[{"parts":[{"text":"hello"}]}]})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap()
        .with_context(json!({"stream":stream}).as_object().unwrap().clone()),
    ));
    let kind = ProviderKind::new("antigravity").unwrap();
    let model = ProviderModel::new(
        kind.clone(),
        UpstreamModelId::new(model_id).unwrap(),
        ModelCapabilities::new(BTreeSet::from([operation.kind()]), None)
            .with_upstream_feature_validation(),
    );
    let snapshot = RuntimeSnapshot::new(
        ConfigRevision::new(1).unwrap(),
        SettingsValues::new(2, "smart", Default::default(), None, None),
        vec![kind],
        vec![model],
        Vec::new(),
    )
    .unwrap();
    let plan = snapshot
        .plan(
            &PublicModelId::new(model_id).unwrap(),
            &operation,
            primary_scope(),
            &RoutingContext::default(),
        )
        .unwrap();
    ProviderRequest::new(operation, plan.candidates()[0].clone())
}

pub(crate) fn diagnostic_context(target: AccountProbeTarget) -> AttemptContext {
    let request_context = RequestAttemptContext::new(
        ModelRequestId::new("req_probe").unwrap(),
        ClientApiKeyId::new("key_probe").unwrap(),
    );
    AttemptContext::new(
        request_context,
        NonZeroU32::MIN,
        SystemTime::now() + Duration::from_secs(5),
        AccountSelectionPolicy::new(RotationStrategy::Smart, NonZeroU32::MIN),
        AccountAttemptContext::diagnostic(Default::default(), target, None),
        None,
        CancellationToken::new(),
    )
}

pub(crate) fn context(
    profile: OpaqueProviderData,
    cancellation: CancellationToken,
) -> AttemptContext {
    context_with_request(
        RequestAttemptContext::new(
            ModelRequestId::new("req_fixture").unwrap(),
            ClientApiKeyId::new("key_fixture").unwrap(),
        )
        .with_request_profile(Some(profile)),
        cancellation,
    )
}

pub(crate) fn context_with_request(
    request: RequestAttemptContext,
    cancellation: CancellationToken,
) -> AttemptContext {
    context_with_policy(
        request,
        AccountSelectionPolicy::new(RotationStrategy::Smart, NonZeroU32::MIN),
        cancellation,
    )
}

pub(crate) fn context_with_policy(
    request: RequestAttemptContext,
    policy: AccountSelectionPolicy,
    cancellation: CancellationToken,
) -> AttemptContext {
    context_with_scope(request, policy, cancellation, primary_scope())
}

pub(crate) fn context_with_scope(
    request: RequestAttemptContext,
    policy: AccountSelectionPolicy,
    cancellation: CancellationToken,
    scope: Arc<FrozenAccountScope>,
) -> AttemptContext {
    AttemptContext::new(
        request,
        NonZeroU32::MIN,
        SystemTime::now() + Duration::from_secs(30),
        policy,
        AccountAttemptContext::new(BTreeSet::new(), None, None).with_account_scope(scope),
        None,
        cancellation,
    )
}

pub(crate) fn account_record() -> gateway_admin::model::accounts::AccountRecord {
    gateway_admin::model::accounts::AccountRecord {
        quota_paused: false,
        quota_settings: Default::default(),
        auto_use_quota_credits: false,
        id: "acct_fixture".into(),
        provider_kind: ProviderKind::new("antigravity").unwrap(),
        groups: vec![],
        name: "Local name".into(),
        notes: None,
        email: None,
        upstream_user_id: Some("fixture-subject".into()),
        upstream_account_id: None,
        plan_type: None,
        authentication_kind: "oauth".into(),
        credential_revision: gateway_admin::model::Revision::new(1).unwrap(),
        has_refresh_token: true,
        access_token_expires_at: Some(chrono::Utc::now() - chrono::Duration::hours(1)),
        next_refresh_at: None,
        enabled: true,
        concurrency_limit: None,
        rpm_limit: None,
        weight: Default::default(),
        model_access: Default::default(),
        outbound_proxy_id: None,
        outbound_proxy: None,
        outbound_proxy_enabled: true,
        outbound_proxy_blocked: false,
        credential_state: CredentialState::Ready,
        credential_observed_at: chrono::Utc::now(),
        quota: QuotaState::unknown(),
        last_error_reason: None,
        last_error_message: None,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    }
}

/// Build the native AICode experience array from concise fixture model entries.
pub(crate) fn aicode_config(catalog: impl serde::Serialize) -> serde_json::Value {
    let mut catalog = serde_json::to_value(catalog).unwrap();
    let models = catalog["models"].as_object_mut().unwrap();
    let experiences: Vec<_> = models
        .iter_mut()
        .map(|(id, model)| {
            model.as_object_mut().unwrap().remove("quotaInfo");
            if model.get("modelId").is_none() {
                model["modelId"] = serde_json::Value::String(id.clone());
            }
            serde_json::json!({"name":id, "model":model})
        })
        .collect();
    let mut surface = serde_json::Map::new();
    if let Some(sorts) = catalog
        .get("agentModelSorts")
        .and_then(serde_json::Value::as_array)
    {
        let ids: Vec<_> = sorts
            .iter()
            .filter_map(|sort| sort.get("groups")?.as_array())
            .flatten()
            .filter_map(|group| group.get("modelIds")?.as_array())
            .flatten()
            .cloned()
            .collect();
        surface.insert(
            "agentExperiences".into(),
            serde_json::json!({"experienceNames":ids}),
        );
    }
    for (from, to) in [
        ("imageGenerationModelIds", "imageGenerationExperiences"),
        ("webSearchModelIds", "webSearchExperiences"),
    ] {
        if let Some(ids) = catalog.get(from) {
            surface.insert(to.into(), serde_json::json!({"experienceNames":ids}));
        }
    }
    serde_json::json!({"availableExperiences":experiences, "agySurfaceConfig":surface})
}

/// 未分配 Cloud Code 项目的个人账号，沿用已授权的 AICode 服务
pub(crate) async fn projectless(server: &wiremock::MockServer) {
    wiremock::Mock::given(wiremock::matchers::path("/v1internal:loadCodeAssist"))
        .and(wiremock::matchers::method("POST"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_json(json!({"allowedTiers":[{"id":"standard-tier"}]})),
        )
        .mount(server)
        .await;
}
