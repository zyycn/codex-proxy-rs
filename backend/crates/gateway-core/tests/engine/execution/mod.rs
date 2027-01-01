//! 执行服务的准入、预算、请求记录与终结行为测试

mod identity;
mod journal;
mod outbound;
mod providers;
use gateway_core::engine::extensions::{ExecutionExtensionIndex, ExecutionExtensionPlans};
use gateway_core::engine::probe::AccountProbeTarget;
use gateway_core::engine::upstream_adapter::{UpstreamAdapterPlan, UpstreamAdapterSelection};
use gateway_core::operation::Feature;
use gateway_core::routing::{
    ContributedModel, ContributedModelAlias, ModelCatalogFilter,
    extensions::{ExtensionSetId, ExtensionSetLease, ExtensionSetReference},
};
use gateway_protocol::request::Daybreak;

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use gateway_core::engine::authentication::ClientIdentityPort;
use gateway_core::engine::budget::{ClientBudgetCharge, ClientBudgetError, ClientBudgetPort};
use gateway_core::error::GatewayError;

#[derive(Default)]
struct Admissions {
    active: Arc<AtomicBool>,
    limits: Mutex<Vec<RateLimits>>,
    release_gate: Mutex<Option<oneshot::Receiver<()>>>,
    releases: AtomicUsize,
}

impl ClientAdmissionPort for Admissions {
    fn abandon(
        &self,
        key: &gateway_core::policy::ClientApiKeyId,
        request: &gateway_core::engine::ModelRequestId,
    ) {
        let _ = futures::FutureExt::now_or_never(self.release(key, request));
    }

    fn admit(
        &self,
        request: ClientAdmissionRequest,
    ) -> BoxFuture<'_, Result<ClientAdmissionDecision, ClientAdmissionError>> {
        Box::pin(async move {
            self.limits.lock().unwrap().push(request.limits);
            assert!(!self.active.swap(true, Ordering::SeqCst));
            Ok(ClientAdmissionDecision::Granted)
        })
    }
    fn release<'a>(
        &'a self,
        _: &'a ClientApiKeyId,
        _: &'a ModelRequestId,
    ) -> BoxFuture<'a, Result<bool, ClientAdmissionError>> {
        Box::pin(async {
            self.releases.fetch_add(1, Ordering::SeqCst);
            let gate = self.release_gate.lock().unwrap().take();
            if let Some(gate) = gate {
                gate.await.expect("release gate");
            }
            Ok(self.active.swap(false, Ordering::SeqCst))
        })
    }
    fn restore(
        &self,
        _: ClientAdmissionRecovery,
    ) -> BoxFuture<'_, Result<ClientAdmissionRestoreResult, ClientAdmissionError>> {
        Box::pin(async { Ok(ClientAdmissionRestoreResult::default()) })
    }
}

#[derive(Default)]
struct Budget {
    reject: bool,
    active: Arc<AtomicBool>,
    charges: Mutex<Vec<ClientBudgetCharge>>,
    settlement_gate: Mutex<Option<oneshot::Receiver<()>>>,
    settlements: AtomicUsize,
    fail_settlement: bool,
}

impl ClientBudgetPort for Budget {
    fn admit(
        &self,
        _: ClientApiKeyId,
        _: ConfigRevision,
    ) -> BoxFuture<'_, Result<Option<ConfigRevision>, GatewayError>> {
        Box::pin(async {
            assert!(self.active.load(Ordering::SeqCst));
            if self.reject {
                Err(
                    GatewayError::new(GatewayErrorKind::BudgetExhausted, "budget exhausted")
                        .with_client_code("key_daily_budget_exceeded"),
                )
            } else {
                Ok(None)
            }
        })
    }
    fn settle(&self, charge: ClientBudgetCharge) -> BoxFuture<'_, Result<(), ClientBudgetError>> {
        Box::pin(async move {
            self.settlements.fetch_add(1, Ordering::SeqCst);
            assert!(
                self.active.load(Ordering::SeqCst),
                "settle before releasing the concurrent request slot"
            );
            let gate = self.settlement_gate.lock().unwrap().take();
            if let Some(gate) = gate {
                gate.await.expect("settlement gate");
            }
            assert!(self.active.load(Ordering::SeqCst));
            self.charges.lock().unwrap().push(charge);
            if self.fail_settlement {
                Err(ClientBudgetError(Some(
                    std::io::Error::other("PRIVATE_SETTLEMENT_CAUSE").into(),
                )))
            } else {
                Ok(())
            }
        })
    }
}

fn service(admissions: Arc<Admissions>, budget: Arc<Budget>) -> DefaultExecutionService {
    DefaultExecutionService::new(
        RuntimeSnapshotHandle::new(start_snapshot()),
        Arc::new(TrackingExecutionStore::default()),
        ProviderRegistry::default(),
        admissions,
        Arc::new(UnusedContinuation),
        Arc::new(RecordingClientApiKeyUsage::default()),
        Arc::new(crate::RecordingDiagnostics::default()),
    )
    .with_budget(budget)
}

fn request(service: &DefaultExecutionService, transport: ClientTransport) -> StartExecution {
    StartExecution {
        client: service.authenticate("sk_start_test").unwrap(),
        public_model: PublicModelId::new("gpt-start").unwrap(),
        operation: start_operation(),
        metadata: ExecutionRequestMetadata {
            protocol: "openai".to_owned(),
            endpoint: "/v1/responses".to_owned(),
            transport,
            stream: transport != ClientTransport::HttpJson,
            client_ip: None,
            user_agent: None,
            previous_response_id: None,
        },
    }
}

#[test]
fn request_observation_is_stable_across_candidate_order_and_respects_session_ownership() {
    for order in [["alpha", "beta"], ["beta", "alpha"]] {
        for (protocol, state_owner, extension_owned, body, expected) in [
            (
                "openai",
                None,
                false,
                json!({"reasoning":{"effort":"medium"}}),
                "medium",
            ),
            (
                "anthropic",
                None,
                false,
                json!({"output_config":{"effort":" Future-Level "}}),
                "Future-Level",
            ),
            (
                "openai",
                Some("beta"),
                false,
                json!({"previous_response_id":"resp_previous","reasoning":{"effort":"medium"}}),
                "high",
            ),
            (
                "openai",
                Some("unavailable"),
                false,
                json!({"previous_response_id":"resp_previous","reasoning":{"effort":"medium"}}),
                "medium",
            ),
            (
                "openai",
                Some("beta"),
                true,
                json!({"previous_response_id":"resp_previous","reasoning":{"effort":"medium"}}),
                "medium",
            ),
            (
                "openai",
                Some("beta"),
                false,
                json!({"previous_response_id":"resp_previous","reasoning":{"effort":"medium"},"input":[{"type":"configuration_update","reasoning":{}}]}),
                "medium",
            ),
        ] {
            let kinds: Vec<_> = order
                .iter()
                .map(|name| ProviderKind::new(*name).unwrap())
                .collect();
            let directory = RuntimeAccountDirectory::new(
                kinds
                    .iter()
                    .map(|kind| {
                        (
                            ProviderAccountId::new(format!("acct_{}", kind.as_str())).unwrap(),
                            RuntimeAccount::new(kind.clone(), BTreeSet::new()),
                        )
                    })
                    .collect(),
            );
            let snapshot = RuntimeSnapshot::new(
                ConfigRevision::new(1).unwrap(),
                gateway_core::settings::SettingsValues::new(
                    1,
                    "smart",
                    Default::default(),
                    None,
                    None,
                ),
                kinds.clone(),
                kinds
                    .into_iter()
                    .map(|kind| {
                        ProviderModel::new(
                            kind,
                            UpstreamModelId::new("gpt-start").unwrap(),
                            ModelCapabilities::new(BTreeSet::from([OperationKind::Generate]), None)
                                .with_upstream_feature_validation(),
                        )
                    })
                    .collect(),
                vec![ClientPolicy::new(
                    ClientApiKeyId::new("key_start_test").unwrap(),
                    PlaintextClientApiKey::new("sk_start_test").unwrap(),
                    Arc::new(FrozenAccountScope::new(
                        Arc::new(directory),
                        ClientRoutingScope::all_accounts(),
                    )),
                    true,
                    RateLimits::unlimited(),
                )],
            )
            .unwrap();
            let store = Arc::new(TrackingExecutionStore::default());
            let service =
                DefaultExecutionService::new(
                    RuntimeSnapshotHandle::new(snapshot),
                    store.clone(),
                    ProviderRegistry::new(order.map(|name| {
                        Arc::new(SessionObservationProvider(name)) as Arc<dyn Provider>
                    }))
                    .unwrap(),
                    Arc::new(Admissions::default()),
                    Arc::new(UnusedContinuation),
                    Arc::new(RecordingClientApiKeyUsage::default()),
                    Arc::new(crate::RecordingDiagnostics::default()),
                );
            let mut generate = GenerateRequest::from_protocol_payload(
                ProtocolPayload::json_object(protocol, body.as_object().unwrap().clone())
                    .unwrap()
                    .with_context(serde_json::Map::from_iter([(
                        "turn_metadata".to_owned(),
                        json!("{\"request_kind\":\"review\"}"),
                    )])),
            );
            if let Some(owner) = state_owner {
                let mut state = gateway_core::operation::ProviderSessionState::new(
                    owner,
                    serde_json::Map::from_iter([("effort".to_owned(), json!("high"))]),
                )
                .unwrap();
                if extension_owned {
                    state = state.with_extension_owner(
                        gateway_core::operation::ExtensionSessionOwner {
                            instance_id: "plugin".into(),
                            contribution_id: "adapter".into(),
                            adapter_id: "adapter".into(),
                            generation: 1,
                            incarnation: "incarnation".into(),
                            connection_local: true,
                        },
                    );
                }
                generate = generate.with_provider_session_state(state);
            }
            let mut start = request(&service, ClientTransport::HttpJson);
            start.operation = Operation::Generate(generate);
            start.metadata.protocol = protocol.to_owned();
            let started = block_on(service.start(start)).expect("request observation is recorded");
            block_on(started.session.detach_finalize());
            let requests = store.requests.lock().unwrap();
            let recorded = requests.first().expect("logical request");
            assert_eq!(
                recorded.reasoning_effort.as_deref(),
                Some(expected),
                "order={order:?}, state={state_owner:?}, extension={extension_owned}"
            );
            assert_eq!(
                recorded.request_kind.as_deref(),
                (protocol == "openai").then_some("review")
            );
        }
    }
}

struct DirectModelProvider {
    parent: ProviderAccountId,
}

#[async_trait]
impl Provider for DirectModelProvider {
    fn name(&self) -> &'static str {
        "openai"
    }

    fn catalog_generation(&self) -> ProviderCatalogGeneration {
        ProviderCatalogGeneration::default()
    }

    async fn query_model_capabilities(
        &self,
    ) -> Result<Vec<ProviderModelCapabilities>, ProviderError> {
        Ok(Vec::new())
    }

    fn direct_account_model(
        &self,
        _: &PublicModelId,
        _: &Operation,
        _: Option<&gateway_core::operation::ProviderSessionState>,
        _: &gateway_core::settings::SettingsValues,
    ) -> Option<UpstreamModelId> {
        Some(UpstreamModelId::new("review").unwrap())
    }

    async fn allows_direct_model_scope(
        &self,
        _: &Operation,
        _: &ClientApiKeyId,
        scope: &FrozenAccountScope,
        _: gateway_core::account::AccountSelectionPolicy,
    ) -> Result<bool, ProviderError> {
        Ok(scope.allows(&self.parent))
    }

    async fn execute(
        self: Arc<Self>,
        request: ProviderRequest,
        _: AttemptContext,
    ) -> Result<ProviderStream, ProviderError> {
        let candidate = request.candidate();
        assert!(candidate.account_scope().allows(&self.parent));
        let model = candidate.upstream_model().unwrap();
        let metadata = ProviderCallMetadata::new(
            candidate.provider().clone(),
            model.clone(),
            self.parent.clone(),
            UpstreamTransport::new("websocket").unwrap(),
        );
        let response = ResponseMeta::new("resp_direct_model", model.as_str());
        Ok(ProviderStream::new(
            metadata,
            futures::stream::iter([
                Ok(GatewayEvent::Started(response.clone()).into()),
                Ok(GatewayEvent::Completed(response).into()),
            ]),
            (),
        ))
    }
}

#[test]
fn direct_model_uses_the_original_route_when_the_parent_is_outside_its_scope() {
    block_on(async {
        let kind = ProviderKind::new("openai").unwrap();
        let key = ProviderAccountId::new("acct_api_key").unwrap();
        let oauth = ProviderAccountId::new("acct_oauth").unwrap();
        let scope = FrozenAccountScope::new(
            Arc::new(RuntimeAccountDirectory::new(
                [
                    (
                        key.clone(),
                        RuntimeAccount::new(kind.clone(), BTreeSet::new()),
                    ),
                    (
                        oauth.clone(),
                        RuntimeAccount::new(kind.clone(), BTreeSet::new())
                            .with_direct_authentication_kind(Some("oauth".into())),
                    ),
                ]
                .into(),
            )),
            ClientRoutingScope::all_accounts(),
        );
        let snapshot = RuntimeSnapshot::new(
            ConfigRevision::new(1).unwrap(),
            gateway_core::settings::SettingsValues::new(1, "smart", Default::default(), None, None),
            vec![kind.clone()],
            ["gpt-start", "review"]
                .map(|model| {
                    ProviderModel::new(
                        kind.clone(),
                        UpstreamModelId::new(model).unwrap(),
                        ModelCapabilities::new([OperationKind::Generate].into(), None)
                            .with_upstream_feature_validation(),
                    )
                })
                .into(),
            vec![ClientPolicy::new(
                ClientApiKeyId::new("key_start_test").unwrap(),
                PlaintextClientApiKey::new("sk_start_test").unwrap(),
                Arc::new(scope),
                true,
                RateLimits::unlimited(),
            )],
        )
        .unwrap();
        let snapshots = RuntimeSnapshotHandle::new(snapshot);
        for (parent, expected) in [(key, "gpt-start"), (oauth, "review")] {
            let store = Arc::new(TrackingExecutionStore::default());
            let service = DefaultExecutionService::new(
                snapshots.clone(),
                store.clone(),
                ProviderRegistry::new([
                    Arc::new(DirectModelProvider { parent }) as Arc<dyn Provider>
                ])
                .unwrap(),
                Arc::new(Admissions::default()),
                Arc::new(UnusedContinuation),
                Arc::new(RecordingClientApiKeyUsage::default()),
                Arc::new(crate::RecordingDiagnostics::default()),
            );
            let mut started = service
                .start(request(&service, ClientTransport::WebSocket))
                .await
                .unwrap();
            assert!(started.session.next_event().await.unwrap().is_some());
            started.session.detach_finalize().await;
            let attempts = store.attempts.lock().unwrap();
            assert_eq!(attempts.len(), 1);
            assert_eq!(
                attempts[0].upstream_model_id.as_ref().unwrap().as_str(),
                expected
            );
        }
    });
}

struct SessionObservationProvider(&'static str);

#[async_trait]
impl Provider for SessionObservationProvider {
    fn name(&self) -> &'static str {
        self.0
    }

    fn catalog_generation(&self) -> ProviderCatalogGeneration {
        ProviderCatalogGeneration::default()
    }

    fn request_observation(
        &self,
        operation: &Operation,
        _: &ClientApiKeyId,
    ) -> ProviderRequestObservation {
        ProviderRequestObservation {
            previous_reasoning_effort_override: operation
                .provider_session_state(self.0)
                .filter(|state| state.extension_owner().is_none())
                .and_then(|state| state.payload().get("effort"))
                .and_then(Value::as_str)
                .map(str::to_owned),
            ..Default::default()
        }
    }

    async fn query_model_capabilities(
        &self,
    ) -> Result<Vec<ProviderModelCapabilities>, ProviderError> {
        Ok(Vec::new())
    }

    async fn execute(
        self: Arc<Self>,
        _: ProviderRequest,
        _: AttemptContext,
    ) -> Result<ProviderStream, ProviderError> {
        Err(ProviderError::new(
            ProviderErrorKind::Unavailable,
            UpstreamSendState::NotSent,
        ))
    }
}

#[test]
fn default_request_has_no_total_deadline_and_explicit_timeout_can_be_cleared() {
    block_on(async {
        let service = service(Arc::default(), Arc::default());
        let client = request(&service, ClientTransport::HttpSse).client;
        let mut prepared = service.prepare_execution(client).await.unwrap();
        assert!(!prepared.extension_scope().trace().is_enabled());
        assert_eq!(prepared.deadline_at().at(), None);
        let baseline = prepared.request_settings();
        let mut values = baseline.execution_values().unwrap();
        assert_eq!(values.timeout_ms, None);
        values.timeout_ms = Some(1_800_000);
        let limited = baseline
            .replace_execution(&values, "timeout-plugin")
            .unwrap();
        prepared.apply_settings(&limited).unwrap();
        assert_eq!(
            prepared.deadline_at().at().unwrap(),
            prepared.started_at() + Duration::from_secs(1_800)
        );
        values.timeout_ms = None;
        prepared
            .apply_settings(
                &limited
                    .replace_execution(&values, "timeout-plugin")
                    .unwrap(),
            )
            .unwrap();
        assert_eq!(prepared.deadline_at().at(), None);
        values.timeout_ms = Some(0);
        prepared
            .apply_settings(
                &limited
                    .replace_execution(&values, "timeout-plugin")
                    .unwrap(),
            )
            .unwrap();
        assert_eq!(prepared.deadline_at().at(), Some(prepared.started_at()));
        assert!(prepared.deadline_at().is_elapsed());
    });
}

#[test]
fn budget_rejection_releases_client_concurrency_without_creating_a_charge() {
    let admissions = Arc::new(Admissions::default());
    let budget = Arc::new(Budget {
        reject: true,
        active: admissions.active.clone(),
        charges: Mutex::default(),
        ..Default::default()
    });
    let service = service(admissions.clone(), budget.clone());
    for transport in [
        ClientTransport::HttpJson,
        ClientTransport::HttpSse,
        ClientTransport::WebSocket,
    ] {
        let result = block_on(service.start(request(&service, transport)));
        assert!(
            matches!(result, Err(error) if error.client_error_code() == Some("key_daily_budget_exceeded"))
        );
        assert!(!admissions.active.load(Ordering::SeqCst));
        assert!(budget.charges.lock().unwrap().is_empty());
    }
}

#[test]
fn plugin_page_key_selection_uses_normal_root_admission_and_budget() {
    block_on(async {
        let admissions = Arc::new(Admissions::default());
        let budget = Arc::new(Budget {
            reject: true,
            active: admissions.active.clone(),
            ..Default::default()
        });
        let service = service(admissions.clone(), budget.clone());
        let key = ClientApiKeyId::new("key_start_test").unwrap();
        let prepared = service.prepare_plugin_execution(&key).await.unwrap();
        assert_eq!(prepared.client().policy().key_id(), &key);
        let request = request(&service, ClientTransport::HttpSse);
        let result = service
            .start_prepared(
                prepared,
                gateway_core::engine::execution::PreparedExecutionRequest {
                    public_model: request.public_model,
                    operation: request.operation,
                    metadata: request.metadata,
                },
            )
            .await;
        assert!(
            matches!(result, Err(error) if error.client_error_code() == Some("key_daily_budget_exceeded"))
        );
        assert!(!admissions.active.load(Ordering::SeqCst));
        assert!(budget.charges.lock().unwrap().is_empty());
        assert!(
            matches!(service.prepare_plugin_execution(&ClientApiKeyId::new("key_missing").unwrap()).await, Err(error) if error.kind() == GatewayErrorKind::Unauthorized)
        );
    });
}

#[test]
fn provider_http_endpoint_uses_the_same_admission_and_budget_gate() {
    let admissions = Arc::new(Admissions::default());
    let budget = Arc::new(Budget {
        reject: true,
        active: admissions.active.clone(),
        charges: Mutex::default(),
        ..Default::default()
    });
    let service = service(admissions.clone(), budget.clone());
    let operation = Operation::ProviderHttp(
        ProviderHttpRequest::new(
            "models",
            ProviderHttpMethod::Get,
            None,
            Vec::new(),
            RawHttpPayload::new("provider-http", Bytes::new()).expect("HTTP payload"),
        )
        .expect("provider HTTP operation"),
    );
    let result = block_on(service.start_provider_endpoint(StartProviderExecution {
        client: service.authenticate("sk_start_test").expect("client"),
        provider: ProviderKind::new("openai").expect("provider"),
        upstream_model: None,
        operation,
        metadata: ExecutionRequestMetadata {
            protocol: "provider-http".to_owned(),
            endpoint: "/v1/providers/openai/http/models".to_owned(),
            transport: ClientTransport::HttpJson,
            stream: false,
            client_ip: None,
            user_agent: None,
            previous_response_id: None,
        },
    }));

    assert!(
        matches!(result, Err(error) if error.client_error_code() == Some("key_daily_budget_exceeded"))
    );
    assert!(!admissions.active.load(Ordering::SeqCst));
    assert!(budget.charges.lock().unwrap().is_empty());
}

#[test]
fn bound_token_count_reports_an_explicit_unsupported_capability() {
    let admissions = Arc::new(Admissions::default());
    let budget = Arc::new(Budget {
        active: admissions.active.clone(),
        ..Budget::default()
    });
    let service = service(admissions.clone(), budget.clone());
    let operation = Operation::CountTokens(TokenCountRequest::from_raw_json(
        RawJsonPayload::new("token-count", Bytes::from_static(br#"{"input":"hello"}"#))
            .expect("token count payload"),
    ));

    let result = block_on(service.start_provider_endpoint(StartProviderExecution {
        client: service.authenticate("sk_start_test").expect("client"),
        provider: ProviderKind::new("openai").expect("provider"),
        upstream_model: Some(UpstreamModelId::new("gpt-start").expect("model")),
        operation,
        metadata: ExecutionRequestMetadata {
            protocol: "token-count".to_owned(),
            endpoint: "/v1/providers/openai/models/gpt-start/count_tokens".to_owned(),
            transport: ClientTransport::HttpJson,
            stream: false,
            client_ip: None,
            user_agent: None,
            previous_response_id: None,
        },
    }));

    assert!(matches!(result, Err(error) if error.kind() == GatewayErrorKind::Unsupported));
    assert!(!admissions.active.load(Ordering::SeqCst));
    assert!(budget.charges.lock().unwrap().is_empty());
}

#[test]
fn reused_client_uses_updated_limits_for_each_execution() {
    let snapshots = RuntimeSnapshotHandle::new(start_snapshot());
    let admissions = Arc::new(Admissions::default());
    let service = DefaultExecutionService::new(
        snapshots.clone(),
        Arc::new(TrackingExecutionStore::default()),
        ProviderRegistry::default(),
        admissions.clone(),
        Arc::new(UnusedContinuation),
        Arc::new(RecordingClientApiKeyUsage::default()),
        Arc::new(crate::RecordingDiagnostics::default()),
    );
    let client = service.authenticate("sk_start_test").unwrap();
    let limited = RateLimits {
        max_concurrency: 1,
        requests_per_minute: 1,
    };
    for (revision, limits) in [(2, limited), (3, RateLimits::unlimited())] {
        snapshots.publish(start_snapshot_with_policy(
            revision,
            true,
            limits,
            FastMode::Default,
        ));
        let mut next = request(&service, ClientTransport::WebSocket);
        next.client = client.clone();
        let started = block_on(service.start(next)).expect("new execution");
        block_on(started.session.detach_finalize());
    }
    assert_eq!(
        *admissions.limits.lock().unwrap(),
        vec![limited, RateLimits::unlimited()]
    );
}

#[test]
fn reused_client_cannot_start_after_key_disable_or_snapshot_suspension() {
    for suspend in [false, true] {
        let snapshots = RuntimeSnapshotHandle::new(start_snapshot());
        let admissions = Arc::new(Admissions::default());
        let service = DefaultExecutionService::new(
            snapshots.clone(),
            Arc::new(TrackingExecutionStore::default()),
            ProviderRegistry::default(),
            admissions.clone(),
            Arc::new(UnusedContinuation),
            Arc::new(RecordingClientApiKeyUsage::default()),
            Arc::new(crate::RecordingDiagnostics::default()),
        );
        let next = request(&service, ClientTransport::WebSocket);
        if suspend {
            snapshots.suspend();
        } else {
            snapshots.publish(start_snapshot_with_policy(
                2,
                false,
                RateLimits::unlimited(),
                FastMode::Default,
            ));
        }
        let result = block_on(service.start(next));
        let expected = if suspend {
            GatewayErrorKind::RuntimeConfigurationUnavailable
        } else {
            GatewayErrorKind::Unauthorized
        };
        assert!(matches!(result, Err(error) if error.kind() == expected));
        assert!(admissions.limits.lock().unwrap().is_empty());
    }
}

struct FrontendAuthenticationFixture {
    decisions: Mutex<VecDeque<FrontendAuthenticationDecision>>,
    identities: BTreeMap<String, ClientApiKeyId>,
    exclusive: bool,
    calls: AtomicUsize,
}

impl FrontendAuthenticationPlan for FrontendAuthenticationFixture {
    fn authenticate<'a>(
        &'a self,
        _: &'a ClientAuthenticationRequest,
    ) -> BoxFuture<'a, Result<FrontendAuthenticationDecision, FrontendAuthenticationError>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.decisions
                .lock()
                .unwrap()
                .pop_front()
                .ok_or(FrontendAuthenticationError)
        })
    }

    fn client_key_id(&self, principal: &str) -> Option<ClientApiKeyId> {
        self.identities.get(principal).cloned()
    }

    fn exclusive(&self) -> bool {
        self.exclusive
    }
}

struct AuthenticationGeneration(Arc<dyn FrontendAuthenticationPlan>);

impl ExtensionSetLease for AuthenticationGeneration {
    fn is_ready(&self) -> bool {
        Arc::strong_count(&self.0) > 0
    }
}

fn authentication_generation(
    index: &FrontendAuthenticationExtensionIndex,
    id: &str,
    plan: Arc<dyn FrontendAuthenticationPlan>,
) -> ExtensionSetReference {
    let id = ExtensionSetId::new(id.to_owned()).unwrap();
    let plan = index.register(id.clone(), plan).unwrap();
    ExtensionSetReference::new(id, Arc::new(AuthenticationGeneration(plan)))
}

#[test]
fn reused_client_is_reauthenticated_by_the_current_frontend_plan_without_identity_drift() {
    block_on(async {
        let authentication = FrontendAuthenticationExtensionIndex::default();
        let initial_plan = Arc::new(FrontendAuthenticationFixture {
            decisions: Mutex::new(VecDeque::from([
                FrontendAuthenticationDecision::Authenticated {
                    principal: "external-user".into(),
                },
            ])),
            identities: BTreeMap::from([(
                "external-user".into(),
                ClientApiKeyId::new("key_start_test").unwrap(),
            )]),
            exclusive: true,
            calls: AtomicUsize::new(0),
        });
        let initial = start_snapshot().with_extensions(Some(authentication_generation(
            &authentication,
            "authentication-first",
            initial_plan.clone(),
        )));
        let snapshots = RuntimeSnapshotHandle::new(initial);
        let admissions = Arc::new(Admissions::default());
        let service = DefaultExecutionService::new(
            snapshots.clone(),
            Arc::new(TrackingExecutionStore::default()),
            ProviderRegistry::default(),
            admissions.clone(),
            Arc::new(UnusedContinuation),
            Arc::new(RecordingClientApiKeyUsage::default()),
            Arc::new(crate::RecordingDiagnostics::default()),
        )
        .with_frontend_authentication(authentication.clone());
        let client = service
            .authenticate_request(
                ClientAuthenticationRequest::new("External controlled-fixture").unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(initial_plan.calls.load(Ordering::SeqCst), 1);

        let replacement_plan = Arc::new(FrontendAuthenticationFixture {
            decisions: Mutex::new(VecDeque::from([
                FrontendAuthenticationDecision::Authenticated {
                    principal: "external-user".into(),
                },
            ])),
            identities: BTreeMap::from([(
                "external-user".into(),
                ClientApiKeyId::new("another-key").unwrap(),
            )]),
            exclusive: true,
            calls: AtomicUsize::new(0),
        });
        snapshots.publish(
            start_snapshot().with_extensions(Some(authentication_generation(
                &authentication,
                "authentication-second",
                replacement_plan.clone(),
            ))),
        );
        let mut next = request(&service, ClientTransport::WebSocket);
        next.client = client;
        let result = service.start(next).await;
        assert!(matches!(result, Err(error) if error.kind() == GatewayErrorKind::Unauthorized));
        assert_eq!(replacement_plan.calls.load(Ordering::SeqCst), 1);
        assert!(admissions.limits.lock().unwrap().is_empty());
    });
}

#[test]
fn cancellation_and_pre_send_failure_settle_zero_and_release_concurrency_for_all_transports() {
    let admissions = Arc::new(Admissions::default());
    let budget = Arc::new(Budget {
        reject: false,
        active: admissions.active.clone(),
        charges: Mutex::default(),
        ..Default::default()
    });
    let service = service(admissions.clone(), budget.clone());
    for transport in [
        ClientTransport::HttpJson,
        ClientTransport::HttpSse,
        ClientTransport::WebSocket,
    ] {
        for detach in [true, false] {
            let mut started = block_on(service.start(request(&service, transport))).unwrap();
            assert!(admissions.active.load(Ordering::SeqCst));
            if detach {
                block_on(started.session.detach_finalize());
            } else {
                assert!(block_on(started.session.next_event()).is_err());
                block_on(started.session.detach_finalize());
            }
            assert!(!admissions.active.load(Ordering::SeqCst));
        }
    }
    let charges = budget.charges.lock().unwrap();
    assert_eq!(
        charges.len(),
        6,
        "one settlement per request, including detached finalized sessions"
    );
    assert!(
        charges
            .iter()
            .all(|charge| charge.amount_usd == gateway_core::metering::Decimal::ZERO)
    );
}

fn early_failure_service(
    store: Arc<TrackingExecutionStore>,
    admissions: Arc<Admissions>,
    budget: Arc<Budget>,
) -> DefaultExecutionService {
    DefaultExecutionService::new(
        RuntimeSnapshotHandle::new(start_snapshot()),
        store,
        ProviderRegistry::new([Arc::new(LocalFailingProvider) as Arc<dyn Provider>]).unwrap(),
        admissions,
        Arc::new(UnusedContinuation),
        Arc::new(RecordingClientApiKeyUsage::default()),
        Arc::new(crate::RecordingDiagnostics::default()),
    )
    .with_budget(budget)
}

fn assert_early_failure_recorded(
    store: &TrackingExecutionStore,
    request_id: &ModelRequestId,
    transport: ClientTransport,
) {
    assert_eq!(store.creates.load(Ordering::SeqCst), 1);
    assert_eq!(store.finalizes.load(Ordering::SeqCst), 1);
    assert!(store.attempts.lock().unwrap().is_empty());
    let requests = store.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.id, *request_id);
    assert_eq!(request.client_api_key_ref.as_str(), "key_start_test");
    assert_eq!(request.client_api_key_name_snapshot, None);
    assert_eq!(request.protocol, "openai");
    assert_eq!(request.endpoint, "/v1/responses");
    assert_eq!(request.client_transport, transport.as_str());
    assert_eq!(request.operation, OperationKind::Generate);
    assert_eq!(
        request.requested_model.as_ref().map(PublicModelId::as_str),
        Some("gpt-start")
    );
    let finalizations = store.finalizations.lock().unwrap();
    assert_eq!(finalizations.len(), 1);
    let finalization = &finalizations[0];
    assert_eq!(finalization.request_id, *request_id);
    assert_eq!(finalization.outcome, ExecutionOutcome::Failed);
    assert_eq!(finalization.send_state, UpstreamSendState::NotSent);
    assert_eq!(finalization.attempt_count, 0);
    assert!(finalization.downstream_committed_at.is_none());
    assert!(finalization.upstream_request_id.is_none());
    assert!(finalization.upstream_response_id.is_none());
    assert!(finalization.upstream_status_code.is_none());
    assert!(finalization.upstream_transport.is_none());
    assert!(finalization.http_version.is_none());
    assert!(finalization.websocket_pool.is_none());
    assert!(finalization.provider_metadata_json.is_none());
    assert_eq!(
        finalization
            .error
            .as_ref()
            .expect("original failure")
            .kind(),
        GatewayErrorKind::Unsupported,
        "detached cancellation must not replace the original provider failure"
    );
    assert_eq!(finalization.usage, Default::default());
    assert!(finalization.cost.total().is_none());
}

fn assert_zero_cleanup_completed(
    admissions: &Admissions,
    budget: &Budget,
    store: &TrackingExecutionStore,
    request_id: &ModelRequestId,
) {
    assert!(!admissions.active.load(Ordering::SeqCst));
    assert_eq!(admissions.releases.load(Ordering::SeqCst), 1);
    assert_eq!(budget.settlements.load(Ordering::SeqCst), 1);
    let charges = budget.charges.lock().unwrap();
    assert_eq!(charges.len(), 1);
    assert_eq!(charges[0].request_id, *request_id);
    assert_eq!(charges[0].key_id.as_str(), "key_start_test");
    assert_eq!(charges[0].amount_usd, Decimal::ZERO);
    assert_eq!(
        charges[0].completed_at,
        store.finalizations.lock().unwrap()[0].completed_at,
        "settlement must retain the original failure completion time"
    );
}

#[test]
fn early_provider_failure_records_request_and_settles_zero_for_all_transports() {
    block_on(async {
        for transport in [
            ClientTransport::HttpJson,
            ClientTransport::HttpSse,
            ClientTransport::WebSocket,
        ] {
            let store = Arc::new(TrackingExecutionStore::default());
            let admissions = Arc::new(Admissions::default());
            let budget = Arc::new(Budget {
                active: admissions.active.clone(),
                ..Default::default()
            });
            let service = early_failure_service(store.clone(), admissions.clone(), budget.clone());
            let mut started = service.start(request(&service, transport)).await.unwrap();
            assert!(admissions.active.load(Ordering::SeqCst));
            assert_eq!(store.creates.load(Ordering::SeqCst), 0);
            let error = if transport == ClientTransport::HttpJson {
                started.session.collect_uncommitted().await.unwrap_err()
            } else {
                started.session.next_event().await.unwrap_err()
            };
            assert!(matches!(
                error,
                EngineError::Provider(error)
                    if error.kind() == ProviderErrorKind::Unsupported
                        && error.send_state() == UpstreamSendState::NotSent
            ));
            assert!(started.session.is_finalized());
            assert_early_failure_recorded(&store, &started.request_id, transport);
            assert_zero_cleanup_completed(&admissions, &budget, &store, &started.request_id);
            assert!(started.session.next_event().await.unwrap().is_none());
            started.session.detach_finalize().await;
            assert_early_failure_recorded(&store, &started.request_id, transport);
            assert_zero_cleanup_completed(&admissions, &budget, &store, &started.request_id);
        }
    });
}

#[test]
fn detached_early_failure_resumes_cancelled_store_write_and_settles_once_for_all_transports() {
    block_on(async {
        for transport in [
            ClientTransport::HttpJson,
            ClientTransport::HttpSse,
            ClientTransport::WebSocket,
        ] {
            for suspend_create in [true, false] {
                let (complete_write, write_gate) = oneshot::channel();
                let store = Arc::new(TrackingExecutionStore::default());
                if suspend_create {
                    *store.create_gate.lock().unwrap() = Some(write_gate);
                } else {
                    *store.finalize_gate.lock().unwrap() = Some(write_gate);
                }
                let (complete_release, release_gate) = oneshot::channel();
                let admissions = Arc::new(Admissions {
                    release_gate: Mutex::new(Some(release_gate)),
                    ..Default::default()
                });
                let (complete_settlement, settlement_gate) = oneshot::channel();
                let budget = Arc::new(Budget {
                    active: admissions.active.clone(),
                    settlement_gate: Mutex::new(Some(settlement_gate)),
                    ..Default::default()
                });
                let service =
                    early_failure_service(store.clone(), admissions.clone(), budget.clone());
                let mut started = service.start(request(&service, transport)).await.unwrap();
                let mut next = started.session.next_event();
                assert!(futures::poll!(next.as_mut()).is_pending());
                drop(next);
                assert!(!started.session.is_finalized());
                assert_eq!(store.creates.load(Ordering::SeqCst), 1);
                assert_eq!(
                    store.finalizes.load(Ordering::SeqCst),
                    usize::from(!suspend_create)
                );
                assert_eq!(
                    store.requests.lock().unwrap().len(),
                    usize::from(!suspend_create)
                );
                assert!(store.finalizations.lock().unwrap().is_empty());
                assert_eq!(budget.settlements.load(Ordering::SeqCst), 0);
                assert_eq!(admissions.releases.load(Ordering::SeqCst), 0);
                assert!(admissions.active.load(Ordering::SeqCst));

                let mut shutdown = std::pin::pin!(service.shutdown_executions());
                assert!(futures::poll!(shutdown.as_mut()).is_pending());
                let mut detached = started.session.detach_finalize();
                assert!(futures::poll!(detached.as_mut()).is_pending());
                assert_eq!(store.creates.load(Ordering::SeqCst), 1);
                assert_eq!(
                    store.finalizes.load(Ordering::SeqCst),
                    usize::from(!suspend_create)
                );
                // receiver 已从 Store 替身取走；只有延续原 future 才能继续接收此信号
                assert!(futures::poll!(shutdown.as_mut()).is_pending());
                complete_write
                    .send(())
                    .expect("detached cleanup retains the original store write");
                assert!(futures::poll!(detached.as_mut()).is_pending());
                assert_early_failure_recorded(&store, &started.request_id, transport);
                assert_eq!(budget.settlements.load(Ordering::SeqCst), 1);
                assert!(budget.charges.lock().unwrap().is_empty());
                assert_eq!(admissions.releases.load(Ordering::SeqCst), 0);
                assert!(admissions.active.load(Ordering::SeqCst));

                assert!(futures::poll!(shutdown.as_mut()).is_pending());
                complete_settlement.send(()).expect("original settlement");
                assert!(futures::poll!(detached.as_mut()).is_pending());
                assert_eq!(budget.settlements.load(Ordering::SeqCst), 1);
                {
                    let charges = budget.charges.lock().unwrap();
                    assert_eq!(charges.len(), 1);
                    assert_eq!(charges[0].amount_usd, Decimal::ZERO);
                }
                assert_eq!(admissions.releases.load(Ordering::SeqCst), 1);
                assert!(admissions.active.load(Ordering::SeqCst));
                assert!(futures::poll!(shutdown.as_mut()).is_pending());
                complete_release
                    .send(())
                    .expect("original admission release");
                detached.await;
                assert!(futures::poll!(shutdown.as_mut()).is_ready());
                assert_early_failure_recorded(&store, &started.request_id, transport);
                assert_zero_cleanup_completed(&admissions, &budget, &store, &started.request_id);
            }
        }
    });
}

#[derive(Default)]
struct ChargedProvider {
    policies: Mutex<Vec<FastMode>>,
    fail: bool,
}

#[derive(Debug)]
struct FixedRoutingPolicy {
    decision: Result<ModelRouteDecision, RequestPolicyFault>,
    inputs: Mutex<Vec<ModelRouteInput>>,
}

#[derive(Debug)]
struct RetryTestPolicy {
    decision: Result<RetryDecision, RequestPolicyFault>,
    facts: Arc<Mutex<Vec<gateway_core::engine::policy::RetryFacts>>>,
    observe_effect: bool,
    gate: Mutex<Option<oneshot::Receiver<()>>>,
}

impl RequestPolicyPlan for RetryTestPolicy {
    fn matches(&self, stage: RequestPolicyStage, _: RequestPolicyScope<'_>) -> bool {
        matches!(stage, RequestPolicyStage::Retry)
    }

    fn route_model(
        &self,
        _: ModelRouteInput,
    ) -> BoxFuture<'static, Result<ModelRouteDecision, RequestPolicyFault>> {
        panic!("仅重试策略不应接收模型路由请求")
    }
    fn schedule_account(
        &self,
        _: AccountScheduleInput,
    ) -> BoxFuture<'static, Result<AccountScheduleDecision, RequestPolicyFault>> {
        panic!("仅重试策略不应接收账号调度请求")
    }
    fn retry_decision(
        &self,
        input: gateway_core::engine::policy::RetryInput,
    ) -> BoxFuture<'static, Result<RetryDecision, RequestPolicyFault>> {
        input
            .scope()
            .extensions
            .trace()
            .record("fixture.retry", Value::Null);
        if self.observe_effect {
            input.execution_effects().observe();
        }
        self.facts.lock().unwrap().push(input.facts);
        let decision = self.decision;
        let gate = self.gate.lock().unwrap().take();
        Box::pin(async move {
            if let Some(gate) = gate {
                gate.await.expect("重试策略等待被丢弃");
            }
            decision
        })
    }
}

struct RetryTestProvider {
    error: ProviderError,
    calls: Mutex<Vec<Vec<ProviderAccountId>>>,
}

#[async_trait]
impl Provider for RetryTestProvider {
    fn name(&self) -> &'static str {
        "openai"
    }
    fn catalog_generation(&self) -> ProviderCatalogGeneration {
        ProviderCatalogGeneration::default()
    }
    async fn query_model_capabilities(
        &self,
    ) -> Result<Vec<ProviderModelCapabilities>, ProviderError> {
        Ok(vec![])
    }
    async fn execute(
        self: Arc<Self>,
        request: ProviderRequest,
        attempt: AttemptContext,
    ) -> Result<ProviderStream, ProviderError> {
        let mut calls = self.calls.lock().unwrap();
        calls.push(
            attempt
                .account_scope()
                .unwrap()
                .allowed_account_ids()
                .cloned()
                .collect(),
        );
        if calls.len() > 1 {
            return Err(ProviderError::new(
                ProviderErrorKind::NoEligibleAccount,
                UpstreamSendState::NotSent,
            ));
        }
        let candidate = request.candidate();
        let metadata = ProviderCallMetadata::new(
            candidate.provider().clone(),
            candidate.upstream_model().cloned().unwrap(),
            calls[0][0].clone(),
            UpstreamTransport::new("http").unwrap(),
        );
        Ok(ProviderStream::new(
            metadata,
            futures::stream::iter([Err(self.error.stable_snapshot())]),
            (),
        ))
    }
}

#[test]
fn generation_and_retry_use_only_groups_authorizing_the_entire_operation() {
    use gateway_core::account::GroupPermissions;
    let images = AccountGroupId::new("grp_11111111111111111111111111111111").unwrap();
    let agents = AccountGroupId::new("grp_22222222222222222222222222222222").unwrap();
    let openai = ProviderKind::new("openai").unwrap();
    let first = ProviderAccountId::new("acct_openai").unwrap();
    let second = ProviderAccountId::new("acct_subagent").unwrap();
    let directory = RuntimeAccountDirectory::new(
        [
            (
                first.clone(),
                RuntimeAccount::new(openai.clone(), [images.clone()].into()),
            ),
            (
                second.clone(),
                RuntimeAccount::new(openai.clone(), [agents.clone()].into()),
            ),
        ]
        .into(),
    )
    .with_group_permissions(
        [
            (
                images.clone(),
                GroupPermissions {
                    subagents: false,
                    ..Default::default()
                },
            ),
            (
                agents.clone(),
                GroupPermissions {
                    image_generation: false,
                    ..Default::default()
                },
            ),
        ]
        .into(),
    );
    let scope = ClientRoutingScope::restricted(
        vec![
            RoutingGroupSnapshot::new(images.clone(), "Images".to_owned()),
            RoutingGroupSnapshot::new(agents.clone(), "Agents".to_owned()),
        ],
        [images, agents].into(),
        [openai.clone()].into(),
    )
    .unwrap();
    let snapshot = scoped_request_policy_snapshot(&[openai], Arc::new(directory), scope);
    let handle = RuntimeSnapshotHandle::new(snapshot);
    for (image, agent, expected) in [
        (false, false, vec![first.clone(), second.clone()]),
        (true, false, vec![first]),
        (false, true, vec![second]),
        (true, true, vec![]),
    ] {
        block_on(async {
            let provider = Arc::new(RetryTestProvider {
                error: ProviderError::new(ProviderErrorKind::Transport, UpstreamSendState::NotSent)
                    .with_replay_safe(),
                calls: Mutex::default(),
            });
            let service = DefaultExecutionService::new(
                handle.clone(),
                Arc::new(TrackingExecutionStore::default()),
                ProviderRegistry::new([provider.clone() as Arc<dyn Provider>]).unwrap(),
                Arc::new(Admissions::default()),
                Arc::new(UnusedContinuation),
                Arc::new(RecordingClientApiKeyUsage::default()),
                Arc::new(crate::RecordingDiagnostics::default()),
            );
            let mut input = request(&service, ClientTransport::HttpJson);
            let mut body = json!({"model":"gpt-start","input":"test"});
            if image {
                body["tools"] = json!([{"type":"image_generation"}]);
            }
            if agent {
                body["client_metadata"] = json!({"x-openai-subagent":"collab_spawn"});
            }
            input.operation = Operation::Generate(GenerateRequest::from_protocol_payload(
                ProtocolPayload::json_object("openai", body.as_object().unwrap().clone()).unwrap(),
            ));
            let result = service.start(input).await;
            if expected.is_empty() {
                assert!(
                    matches!(result, Err(error) if error.kind() == GatewayErrorKind::PolicyDenied)
                );
                assert!(provider.calls.lock().unwrap().is_empty());
            } else {
                let mut started = result
                    .unwrap_or_else(|error| panic!("image={image}, agent={agent}: {error:?}"));
                assert!(started.session.collect_uncommitted().await.is_err());
                assert_eq!(
                    *provider.calls.lock().unwrap(),
                    [expected.clone(), expected]
                );
            }
        });
    }
}

#[test]
fn retry_policy_can_stop_but_cannot_bypass_replay_safety() {
    use RetryDecision::{Delegate, Retry, Stop};
    use UpstreamSendState::{Ambiguous, NotSent, Sent};
    for (decision, send_state, observe_effect, expected_allowed, expected_calls, fault) in [
        (Ok(Stop), NotSent, false, true, 1, false),
        (Ok(Delegate), NotSent, false, true, 2, false),
        (Ok(Retry), NotSent, false, true, 2, false),
        (Ok(Retry), Ambiguous, false, false, 1, true),
        (Ok(Retry), Sent, false, false, 1, true),
        (Ok(Retry), NotSent, true, true, 1, false),
        (Ok(Delegate), NotSent, true, true, 1, false),
        (Err(RequestPolicyFault), NotSent, true, true, 1, true),
        (Err(RequestPolicyFault), NotSent, false, true, 1, true),
    ] {
        block_on(async {
            let error = ProviderError::new(ProviderErrorKind::Transport, send_state);
            let error = if send_state != Sent {
                error.with_replay_safe()
            } else {
                error
            };
            let provider = Arc::new(RetryTestProvider {
                error,
                calls: Mutex::default(),
            });
            let facts = Arc::new(Mutex::new(vec![]));
            let generation = super::extensions::reference("retry-policy");
            let policies = RequestPolicyExtensionIndex::default();
            let _owner = policies
                .register(
                    generation.id().clone(),
                    Arc::new(RetryTestPolicy {
                        decision,
                        facts: facts.clone(),
                        observe_effect,
                        gate: Mutex::default(),
                    }),
                )
                .unwrap();
            let store = Arc::new(TrackingExecutionStore::default());
            let service = DefaultExecutionService::new(
                RuntimeSnapshotHandle::new(request_policy_snapshot(
                    generation,
                    &[ProviderKind::new("openai").unwrap()],
                )),
                store.clone(),
                ProviderRegistry::new([provider.clone() as Arc<dyn Provider>]).unwrap(),
                Arc::new(Admissions::default()),
                Arc::new(UnusedContinuation),
                Arc::new(RecordingClientApiKeyUsage::default()),
                Arc::new(crate::RecordingDiagnostics::default()),
            )
            .with_request_policies(policies);
            let mut started = service
                .start(request(&service, ClientTransport::HttpJson))
                .await
                .unwrap();
            assert!(matches!(
                started.session.collect_uncommitted().await,
                Err(EngineError::Provider(error)) if error.kind() == ProviderErrorKind::Transport
            ));
            assert_eq!(provider.calls.lock().unwrap().len(), expected_calls);
            let observed = facts.lock().unwrap();
            assert_eq!(observed.len(), expected_calls);
            assert_eq!(observed[0].retry_allowed, expected_allowed);
            assert_eq!(observed[0].send_state, send_state);
            assert_eq!(observed[0].remaining_routing_attempts, 31);
            let finalizations = store.finalizations.lock().unwrap();
            assert_eq!(finalizations.len(), 1);
            let finalization = &finalizations[0];
            assert_eq!(
                finalization.send_state,
                if observe_effect {
                    Ambiguous
                } else {
                    send_state
                }
            );
            let trace: Value =
                serde_json::from_str(finalization.diagnostic_trace_json.as_deref().unwrap())
                    .unwrap();
            let evidence = trace["events"]
                .as_array()
                .unwrap()
                .iter()
                .find(|event| event["stage"] == "retry.policy")
                .unwrap();
            assert_eq!(evidence["data"]["policyFault"], fault);
            assert_eq!(evidence["data"]["policyStopped"], decision == Ok(Stop));
            assert_eq!(
                evidence["data"]["errorKind"],
                ProviderErrorKind::Transport.as_str()
            );
            let attempts: Vec<_> = trace["events"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|event| event["stage"] == "fixture.retry")
                .map(|event| event["attemptIndex"].as_u64().unwrap())
                .collect();
            assert_eq!(attempts, (1..=expected_calls as u64).collect::<Vec<_>>());
        });
    }
}

#[test]
fn retry_policy_fault_or_cancellation_after_interrupted_read_never_restarts_or_switches_provider() {
    use futures::FutureExt;
    for (behavior, failure) in [
        (
            ObservationProviderBehavior::CapacityFailure,
            Some(ProviderErrorKind::NoEligibleAccount),
        ),
        (
            ObservationProviderBehavior::RetryableFailure,
            Some(ProviderErrorKind::Transport),
        ),
        (ObservationProviderBehavior::CapacityFailure, None),
        (ObservationProviderBehavior::RetryableFailure, None),
    ] {
        block_on(async {
            let first = Arc::new(ObservationProvider {
                name: "openai",
                behavior,
                calls: AtomicUsize::new(0),
            });
            let second = Arc::new(ObservationProvider {
                name: "xai",
                behavior: ObservationProviderBehavior::CompleteWithUsage,
                calls: AtomicUsize::new(0),
            });
            let generation = super::extensions::reference("retry-interrupted");
            let policies = RequestPolicyExtensionIndex::default();
            let (release, gate) = oneshot::channel();
            let facts = Arc::new(Mutex::new(Vec::new()));
            let _owner = policies
                .register(
                    generation.id().clone(),
                    Arc::new(RetryTestPolicy {
                        decision: Err(RequestPolicyFault),
                        facts: facts.clone(),
                        observe_effect: false,
                        gate: Mutex::new(Some(gate)),
                    }),
                )
                .unwrap();
            let admissions = Arc::new(Admissions::default());
            let budget = Arc::new(Budget {
                active: admissions.active.clone(),
                ..Default::default()
            });
            let service = DefaultExecutionService::new(
                RuntimeSnapshotHandle::new(fallback_observation_snapshot(generation)),
                Arc::new(TrackingExecutionStore::default()),
                ProviderRegistry::new([
                    first.clone() as Arc<dyn Provider>,
                    second.clone() as Arc<dyn Provider>,
                ])
                .unwrap(),
                admissions.clone(),
                Arc::new(UnusedContinuation),
                Arc::new(RecordingClientApiKeyUsage::default()),
                Arc::new(crate::RecordingDiagnostics::default()),
            )
            .with_request_policies(policies)
            .with_budget(budget.clone());
            let mut started = service
                .start(request(&service, ClientTransport::HttpSse))
                .await
                .unwrap();
            assert!(started.session.next_event().now_or_never().is_none());
            assert!(facts.lock().unwrap()[0].retry_allowed);
            assert!(started.session.next_event().now_or_never().is_none());
            if let Some(failure) = failure {
                release.send(()).unwrap();
                let Err(EngineError::Provider(error)) = started.session.next_event().await else {
                    panic!("策略故障后应保留原 Provider 错误");
                };
                assert_eq!(error.kind(), failure);
                if failure == ProviderErrorKind::Transport {
                    assert_eq!(error.upstream_status(), Some(503));
                    assert_eq!(error.retry_after(), Some(Duration::from_millis(750)));
                }
            } else {
                started.session.cancel();
                assert!(matches!(
                    started.session.next_event().await,
                    Err(EngineError::Cancelled)
                ));
                assert!(release.is_canceled());
            }
            assert!(started.session.next_event().await.unwrap().is_none());
            assert_eq!(first.calls.load(Ordering::SeqCst), 1);
            assert_eq!(second.calls.load(Ordering::SeqCst), 0);
            assert_eq!(facts.lock().unwrap().len(), 1);
            assert_eq!(admissions.releases.load(Ordering::SeqCst), 1);
            let charges = budget.charges.lock().unwrap();
            assert_eq!(charges.len(), 1);
            assert_eq!(charges[0].amount_usd, Decimal::ZERO);
        });
    }
}

#[test]
fn retry_policy_fault_after_delivery_preserves_usage_and_releases_admission() {
    block_on(async {
        let generation = super::extensions::reference("retry-charged");
        let policies = RequestPolicyExtensionIndex::default();
        let facts = Arc::new(Mutex::new(Vec::new()));
        let _owner = policies
            .register(
                generation.id().clone(),
                Arc::new(RetryTestPolicy {
                    decision: Err(RequestPolicyFault),
                    facts: facts.clone(),
                    observe_effect: false,
                    gate: Mutex::default(),
                }),
            )
            .unwrap();
        let admissions = Arc::new(Admissions::default());
        let budget = Arc::new(Budget {
            active: admissions.active.clone(),
            ..Default::default()
        });
        let provider = Arc::new(ChargedProvider {
            fail: true,
            ..Default::default()
        });
        let service = DefaultExecutionService::new(
            RuntimeSnapshotHandle::new(start_snapshot().with_extensions(Some(generation))),
            Arc::new(TrackingExecutionStore::default()),
            ProviderRegistry::new([provider.clone() as Arc<dyn Provider>]).unwrap(),
            admissions.clone(),
            Arc::new(UnusedContinuation),
            Arc::new(RecordingClientApiKeyUsage::default()),
            Arc::new(crate::RecordingDiagnostics::default()),
        )
        .with_request_policies(policies)
        .with_budget(budget.clone());
        let mut started = service
            .start(request(&service, ClientTransport::HttpSse))
            .await
            .unwrap();
        consume_charged_prefix(started.session.as_mut()).await;
        assert!(matches!(started.session.next_event().await,
            Err(EngineError::Provider(error)) if error.kind() == ProviderErrorKind::InvalidRequest
        ));
        assert_eq!(provider.policies.lock().unwrap().len(), 1);
        let facts = facts.lock().unwrap();
        assert_eq!(facts.len(), 1);
        assert!(!facts[0].retry_allowed);
        assert_eq!(facts[0].send_state, UpstreamSendState::Sent);
        assert_cleanup_completed(&admissions, &budget, &started.request_id);
    });
}

impl RequestPolicyPlan for FixedRoutingPolicy {
    fn route_model(
        &self,
        input: ModelRouteInput,
    ) -> BoxFuture<'static, Result<ModelRouteDecision, RequestPolicyFault>> {
        self.inputs.lock().unwrap().push(input);
        let decision = self.decision.clone();
        Box::pin(async move { decision })
    }

    fn schedule_account(
        &self,
        _: AccountScheduleInput,
    ) -> BoxFuture<'static, Result<AccountScheduleDecision, RequestPolicyFault>> {
        Box::pin(async { Ok(AccountScheduleDecision::Delegate { rules: vec![] }) })
    }
}

#[derive(Debug)]
struct NestedRoutingPolicy;

impl RequestPolicyPlan for NestedRoutingPolicy {
    fn route_model(
        &self,
        input: ModelRouteInput,
    ) -> BoxFuture<'static, Result<ModelRouteDecision, RequestPolicyFault>> {
        let provider = if input.scope().extensions.contains("nested-fixture") {
            "nested"
        } else {
            "openai"
        };
        Box::pin(async move {
            Ok(ModelRouteDecision::Route {
                provider: Some(ProviderKind::new(provider).unwrap()),
                model: None,
            })
        })
    }

    fn schedule_account(
        &self,
        _: AccountScheduleInput,
    ) -> BoxFuture<'static, Result<AccountScheduleDecision, RequestPolicyFault>> {
        Box::pin(async { Ok(AccountScheduleDecision::Delegate { rules: vec![] }) })
    }
}

#[derive(Debug)]
struct EffectObservingPolicy;

impl RequestPolicyPlan for EffectObservingPolicy {
    fn route_model(
        &self,
        input: ModelRouteInput,
    ) -> BoxFuture<'static, Result<ModelRouteDecision, RequestPolicyFault>> {
        input.execution_effects().observe();
        Box::pin(async { Ok(ModelRouteDecision::Unhandled) })
    }

    fn schedule_account(
        &self,
        _: AccountScheduleInput,
    ) -> BoxFuture<'static, Result<AccountScheduleDecision, RequestPolicyFault>> {
        Box::pin(async { Ok(AccountScheduleDecision::Delegate { rules: vec![] }) })
    }
}

struct ProcessingProvider;

#[async_trait]
impl Provider for ProcessingProvider {
    fn name(&self) -> &'static str {
        "openai"
    }

    fn catalog_generation(&self) -> ProviderCatalogGeneration {
        ProviderCatalogGeneration::default()
    }

    async fn query_model_capabilities(
        &self,
    ) -> Result<Vec<ProviderModelCapabilities>, ProviderError> {
        Ok(Vec::new())
    }

    async fn execute(
        self: Arc<Self>,
        request: ProviderRequest,
        _: AttemptContext,
    ) -> Result<ProviderStream, ProviderError> {
        let candidate = request.candidate();
        let provider = candidate.provider().clone();
        let account = ProviderAccountId::new("acct_openai").unwrap();
        let transport = UpstreamTransport::new("websocket").unwrap();
        let metadata = ProviderCallMetadata::new(
            provider,
            candidate.upstream_model().cloned().unwrap(),
            account,
            transport,
        );
        let response = ResponseMeta::new("response-policy", "gpt-start");
        let event = |event_type: &str, fact| {
            ProviderEvent::canonical_with_wire(
                vec![fact],
                ProtocolWireEvent::json(
                    "openai",
                    Some(event_type.to_owned()),
                    json!({"type": event_type, "future": {"nested": true}}),
                )
                .unwrap(),
            )
        };
        Ok(ProviderStream::new(
            metadata,
            futures::stream::iter([
                Ok(event(
                    "response.created",
                    GatewayEvent::Started(response.clone()),
                )),
                Ok(event(
                    "response.completed",
                    GatewayEvent::Completed(response),
                )),
            ]),
            (),
        ))
    }
}

struct PendingNestedProvider;

#[async_trait]
impl Provider for PendingNestedProvider {
    fn name(&self) -> &'static str {
        "nested"
    }

    fn catalog_generation(&self) -> ProviderCatalogGeneration {
        ProviderCatalogGeneration::default()
    }

    async fn query_model_capabilities(
        &self,
    ) -> Result<Vec<ProviderModelCapabilities>, ProviderError> {
        Ok(Vec::new())
    }

    async fn execute(
        self: Arc<Self>,
        request: ProviderRequest,
        _: AttemptContext,
    ) -> Result<ProviderStream, ProviderError> {
        let candidate = request.candidate();
        let metadata = ProviderCallMetadata::new(
            candidate.provider().clone(),
            candidate.upstream_model().cloned().unwrap(),
            ProviderAccountId::new("acct_nested").unwrap(),
            UpstreamTransport::new("websocket").unwrap(),
        );
        Ok(ProviderStream::new(
            metadata,
            futures::stream::pending::<Result<ProviderEvent, ProviderError>>(),
            (),
        ))
    }
}

fn request_policy_snapshot(
    generation: ExtensionSetReference,
    providers: &[ProviderKind],
) -> RuntimeSnapshot {
    let directory = Arc::new(RuntimeAccountDirectory::new(
        providers
            .iter()
            .map(|provider| {
                (
                    ProviderAccountId::new(format!("acct_{}", provider.as_str())).unwrap(),
                    RuntimeAccount::new(provider.clone(), BTreeSet::new()),
                )
            })
            .collect(),
    ));
    scoped_request_policy_snapshot(providers, directory, ClientRoutingScope::all_accounts())
        .with_extensions(Some(generation))
}

fn scoped_request_policy_snapshot(
    providers: &[ProviderKind],
    directory: Arc<RuntimeAccountDirectory>,
    scope: ClientRoutingScope,
) -> RuntimeSnapshot {
    let capabilities =
        ModelCapabilities::new(BTreeSet::from([OperationKind::Generate]), Some(16_000))
            .with_feature(Feature::Tools, gateway_core::routing::SupportLevel::Native);
    RuntimeSnapshot::new(
        ConfigRevision::new(1).unwrap(),
        gateway_core::settings::SettingsValues::new(2, "smart", Default::default(), None, None),
        providers.to_vec(),
        providers
            .iter()
            .map(|provider| {
                ProviderModel::new(
                    provider.clone(),
                    UpstreamModelId::new("gpt-start").unwrap(),
                    capabilities.clone(),
                )
            })
            .collect(),
        vec![ClientPolicy::new(
            ClientApiKeyId::new("key_start_test").unwrap(),
            PlaintextClientApiKey::new("sk_start_test").unwrap(),
            Arc::new(FrozenAccountScope::new(Arc::clone(&directory), scope)),
            true,
            RateLimits::unlimited(),
        )],
    )
    .unwrap()
    .with_account_directory(directory)
}

fn plugin_origin_scope() -> gateway_core::engine::extensions::ExtensionCallScope {
    gateway_core::engine::extensions::ExtensionCallScope::default().with_request(
        gateway_core::engine::extensions::RequestFacts {
            method: "POST".into(),
            uri: "/plugin/proxy".into(),
            http_version: "HTTP/1.1".into(),
            headers: vec![gateway_core::engine::middleware::MiddlewareHeader::new(
                "User-Agent",
                Bytes::from_static(b"fixture-client/494"),
            )],
            peer_addr: None,
            client_ip: Some("192.0.2.49".parse().unwrap()),
        }
        .freeze(),
    )
}

#[test]
fn explicit_key_model_execution_preserves_http_origin_and_leaves_background_origin_unknown() {
    use gateway_core::engine::nested::{BoundModelExecutionRequest, NestedModelExecutionPort};
    block_on(async {
        for has_origin in [true, false] {
            let store = Arc::new(TrackingExecutionStore::default());
            let service = DefaultExecutionService::new(
                RuntimeSnapshotHandle::new(request_policy_snapshot(
                    super::extensions::reference("origin-fixture"),
                    &[ProviderKind::new("openai").unwrap()],
                )),
                store.clone(),
                ProviderRegistry::new([Arc::new(ProcessingProvider) as Arc<dyn Provider>]).unwrap(),
                Arc::new(Admissions::default()),
                Arc::new(UnusedContinuation),
                Arc::new(RecordingClientApiKeyUsage::default()),
                Arc::new(crate::RecordingDiagnostics::default()),
            );
            let input = request(&service, ClientTransport::InternalPlugin);
            let caller = gateway_core::diagnostics::TraceContext::new("caller");
            let client = ClientIdentityPort::resolve_client(
                &service,
                ClientApiKeyId::new("key_start_test").unwrap(),
                None,
            )
            .await
            .unwrap();
            let mut started = NestedModelExecutionPort::start_bound(
                &service,
                BoundModelExecutionRequest {
                    client,
                    initiating_plugin_instance_id: "origin-fixture".into(),
                    cancellation: Default::default(),
                    extension_scope: if has_origin {
                        plugin_origin_scope().with_trace(caller.clone())
                    } else {
                        Default::default()
                    },
                    public_model: input.public_model,
                    operation: input.operation,
                    metadata: input.metadata,
                    provider: None,
                    account: None,
                },
            )
            .await
            .unwrap();
            let mut child = NestedModelExecutionPort::start(
                &service,
                NestedModelExecutionRequest {
                    parent_request_id: started.request_id.clone(),
                    initiating_plugin_instance_id: "nested-origin-fixture".into(),
                    public_model: PublicModelId::new("gpt-start").unwrap(),
                    operation: start_operation(),
                    metadata: request(&service, ClientTransport::InternalPlugin).metadata,
                    provider: None,
                    account: None,
                    parent_account: None,
                },
            )
            .await
            .unwrap();
            let parent_trace = started.session.trace();
            let child_trace = child.session.trace();
            assert_eq!(
                parent_trace.snapshot().unwrap()["requestId"],
                started.request_id.as_str()
            );
            assert_eq!(
                child_trace.snapshot().unwrap()["requestId"],
                child.request_id.as_str()
            );
            child.session.collect_uncommitted().await.unwrap();
            child.session.commit_downstream(Some(200)).await.unwrap();
            child.session.detach_finalize().await;
            assert_eq!(caller.snapshot().unwrap()["totalEvents"], 0);
            assert!(parent_trace.snapshot().unwrap()["stageCounts"]["request.finished"].is_null());
            assert_eq!(
                child_trace.snapshot().unwrap()["stageCounts"]["request.finished"],
                1
            );
            started.session.collect_uncommitted().await.unwrap();
            {
                let requests = store.requests.lock().unwrap();
                assert_eq!(requests.len(), 2);
                for request in requests.iter() {
                    assert_eq!(
                        request.client_ip,
                        has_origin.then(|| "192.0.2.49".parse().unwrap())
                    );
                    assert_eq!(
                        request.user_agent.as_deref(),
                        has_origin.then_some("fixture-client/494")
                    );
                    assert_eq!(
                        request.client_transport,
                        ClientTransport::InternalPlugin.as_str()
                    );
                }
            }
            started.session.detach_finalize().await;
        }
    });
}

#[test]
fn completed_parent_rejects_new_nested_execution_and_cancels_an_active_child() {
    block_on(async {
        let parent_provider = Arc::new(ProcessingProvider);
        let providers = ProviderRegistry::new([
            parent_provider as Arc<dyn Provider>,
            Arc::new(PendingNestedProvider) as Arc<dyn Provider>,
        ])
        .unwrap();
        let provider_index = providers;
        let generation = super::extensions::reference("nested-cancel");
        let policy_index = RequestPolicyExtensionIndex::default();
        let _owner = policy_index
            .register(generation.id().clone(), Arc::new(NestedRoutingPolicy))
            .unwrap();
        let admissions = Arc::new(Admissions::default());
        let service = DefaultExecutionService::new(
            RuntimeSnapshotHandle::new(request_policy_snapshot(
                generation,
                &[
                    ProviderKind::new("openai").unwrap(),
                    ProviderKind::new("nested").unwrap(),
                ],
            )),
            Arc::new(TrackingExecutionStore::default()),
            provider_index.clone(),
            admissions.clone(),
            Arc::new(UnusedContinuation),
            Arc::new(RecordingClientApiKeyUsage::default()),
            Arc::new(crate::RecordingDiagnostics::default()),
        )
        .with_request_policies(policy_index);

        let mut parent = service
            .start(request(&service, ClientTransport::HttpJson))
            .await
            .unwrap();
        let nested_request = |parent_request_id| NestedModelExecutionRequest {
            parent_request_id,
            initiating_plugin_instance_id: "nested-fixture".to_owned(),
            public_model: PublicModelId::new("gpt-start").unwrap(),
            operation: start_operation(),
            metadata: ExecutionRequestMetadata {
                protocol: "openai".to_owned(),
                endpoint: "host.model".to_owned(),
                transport: ClientTransport::InternalPlugin,
                stream: true,
                client_ip: None,
                user_agent: None,
                previous_response_id: None,
            },
            provider: Some(ProviderKind::new("nested").unwrap()),
            account: None,
            parent_account: None,
        };
        let mut child = gateway_core::engine::nested::NestedModelExecutionPort::start(
            &service,
            nested_request(parent.request_id.clone()),
        )
        .await
        .unwrap();

        let events = parent.session.collect_uncommitted().await.unwrap();
        assert!(
            events
                .iter()
                .any(|event| { matches!(event.canonical_facts(), [GatewayEvent::Completed(_)]) })
        );
        parent.session.commit_downstream(Some(200)).await.unwrap();
        assert!(parent.session.is_finalized());

        let new_child = gateway_core::engine::nested::NestedModelExecutionPort::start(
            &service,
            nested_request(parent.request_id.clone()),
        )
        .await;
        assert!(
            matches!(new_child, Err(error) if error.kind() == GatewayErrorKind::PolicyDenied),
            "a finalized parent must be removed from the callback registry"
        );
        assert!(
            matches!(
                child.session.next_event().await,
                Err(EngineError::Cancelled)
            ),
            "an in-flight child must inherit cancellation from the released parent authority"
        );
        child.session.detach_finalize().await;
        parent.session.detach_finalize().await;
        assert_eq!(admissions.limits.lock().unwrap().len(), 1);
        assert_eq!(admissions.releases.load(Ordering::SeqCst), 1);
    });
}

struct TestNativeResponseTranslator;

impl NativeResponseTranslator for TestNativeResponseTranslator {
    fn source_protocol(&self) -> &str {
        "xai"
    }

    fn target_protocol(&self) -> &str {
        "openai"
    }

    fn translate(
        &mut self,
        event: &ProtocolWireEvent,
    ) -> Result<Vec<ProtocolWireEvent>, ProviderError> {
        if event.data().get("drop").and_then(Value::as_bool) == Some(true) {
            return Ok(Vec::new());
        }
        let count = if event.data().get("expand").and_then(Value::as_bool) == Some(true) {
            2
        } else {
            1
        };
        (0..count)
            .map(|part| {
                let mut body = event.data().clone();
                body["native_translated"] = json!(true);
                body["native_part"] = json!(part);
                ProtocolWireEvent::json("openai", event.event_type().map(str::to_owned), body)
                    .map_err(|_| {
                        ProviderError::new(ProviderErrorKind::Protocol, UpstreamSendState::Sent)
                    })
            })
            .collect()
    }
}

struct NativeResponseBoundaryProvider {
    observed_transport: Option<&'static str>,
}

#[async_trait]
impl Provider for NativeResponseBoundaryProvider {
    fn recovered_session_transport(
        &self,
        transport: &UpstreamTransport,
    ) -> Option<UpstreamTransport> {
        (transport.as_str() == "http_sse").then(|| UpstreamTransport::new("previous").unwrap())
    }

    fn name(&self) -> &'static str {
        "xai"
    }

    fn catalog_generation(&self) -> ProviderCatalogGeneration {
        ProviderCatalogGeneration::default()
    }

    async fn query_model_capabilities(
        &self,
    ) -> Result<Vec<ProviderModelCapabilities>, ProviderError> {
        Ok(Vec::new())
    }

    async fn execute(
        self: Arc<Self>,
        request: ProviderRequest,
        _: AttemptContext,
    ) -> Result<ProviderStream, ProviderError> {
        let candidate = request.candidate();
        let response = ResponseMeta::new("response-native-boundary", "gpt-start");
        let event = |event_type: &str, body: Value, facts: Vec<GatewayEvent>| {
            let wire = ProtocolWireEvent::json("xai", Some(event_type.to_owned()), body).unwrap();
            if facts.is_empty() {
                ProviderEvent::wire(wire)
            } else {
                ProviderEvent::canonical_with_wire(facts, wire)
            }
        };
        let mut created = event(
            "response.created",
            json!({"type":"response.created","future":{"nested":true}}),
            vec![GatewayEvent::Started(response.clone())],
        );
        if let Some(transport) = self.observed_transport {
            created.attach_observation(gateway_core::event::ProviderResponseObservation::new(
                UpstreamTransport::new(transport).unwrap(),
            ));
        }
        let events = futures::stream::iter([
            Ok(created),
            Ok(event(
                "response.internal",
                json!({"type":"response.internal","drop":true}),
                vec![GatewayEvent::Usage(Usage {
                    input_tokens: Some(3),
                    total_tokens: Some(3),
                    ..Usage::default()
                })],
            )),
            Ok(event(
                "response.output_text.delta",
                json!({"type":"response.output_text.delta","delta":"hi","expand":true}),
                Vec::new(),
            )),
            Ok(event(
                "response.completed",
                json!({"type":"response.completed"}),
                vec![GatewayEvent::Completed(response)],
            )),
        ]);
        let metadata = ProviderCallMetadata::new(
            candidate.provider().clone(),
            candidate.upstream_model().unwrap().clone(),
            ProviderAccountId::new("acct_xai").unwrap(),
            UpstreamTransport::new("websocket").unwrap(),
        );
        Ok(ProviderStream::new(metadata, events, ())
            .with_native_response_translator(TestNativeResponseTranslator))
    }
}

#[test]
fn native_response_processing_uses_the_real_translation_boundary() {
    check_native_response_observations(None, 4, None);
}

#[test]
fn actual_http_response_links_transport_recovery_without_websocket_events() {
    check_native_response_observations(Some("http_sse"), 0, Some(("xai", "previous")));
}

fn check_native_response_observations(
    observed_transport: Option<&'static str>,
    expected_websocket_events: usize,
    expected_recovery: Option<(&str, &str)>,
) {
    block_on(async {
        let provider_index =
            ProviderRegistry::new([
                Arc::new(NativeResponseBoundaryProvider { observed_transport })
                    as Arc<dyn Provider>,
            ])
            .unwrap();
        let generation = super::extensions::reference("native-response");
        let store = Arc::new(TrackingExecutionStore::default());
        let observer_index = RequestObserverExtensionIndex::default();
        let observer = Arc::new(RecordingRequestObserver::default());
        let _observer_owner = observer_index
            .register(generation.id().clone(), observer.clone())
            .unwrap();
        let service = DefaultExecutionService::new(
            RuntimeSnapshotHandle::new(request_policy_snapshot(
                generation,
                &[ProviderKind::new("xai").unwrap()],
            )),
            store.clone(),
            provider_index.clone(),
            Arc::new(Admissions::default()),
            Arc::new(UnusedContinuation),
            Arc::new(RecordingClientApiKeyUsage::default()),
            Arc::new(crate::RecordingDiagnostics::default()),
        )
        .with_request_observers(observer_index);

        let mut started = service
            .start(request(&service, ClientTransport::HttpJson))
            .await
            .unwrap();
        let events = started.session.collect_uncommitted().await.unwrap();
        assert_eq!(events.len(), 5);
        assert!(events.iter().all(|event| {
            event.wire_event().is_none_or(|wire| {
                wire.protocol() == "openai" && wire.data()["native_translated"] == json!(true)
            })
        }));
        assert_eq!(
            events
                .iter()
                .filter(|event| event.wire_event().is_none())
                .flat_map(ProviderEvent::canonical_facts)
                .filter(|fact| matches!(fact, GatewayEvent::Usage(_)))
                .count(),
            1
        );
        assert_eq!(
            events[0]
                .wire_event()
                .and_then(|wire| wire.data().pointer("/future/nested")),
            Some(&json!(true))
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| event
                    .wire_event()
                    .is_some_and(|wire| wire.data()["expand"] == json!(true)))
                .count(),
            2
        );
        assert_eq!(
            events
                .iter()
                .flat_map(ProviderEvent::canonical_facts)
                .filter(|fact| matches!(fact, GatewayEvent::Started(_)))
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .flat_map(ProviderEvent::canonical_facts)
                .filter(|fact| matches!(fact, GatewayEvent::Completed(_)))
                .count(),
            1
        );

        {
            let websocket = observer.websocket_observations.lock().unwrap();
            assert_eq!(websocket.len(), expected_websocket_events);
            let trace = started.session.trace().snapshot().unwrap();
            let observed = trace["events"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|event| event["stage"] == "fixture.websocket" && event["attemptIndex"] == 1)
                .count();
            assert_eq!(observed, expected_websocket_events);
            assert!(
                websocket
                    .iter()
                    .all(|(protocol, translated)| protocol == "xai" && !*translated)
            );
        }
        started.session.commit_downstream(Some(200)).await.unwrap();
        started.session.detach_finalize().await;
        let finalizations = store.finalizations.lock().unwrap();
        let recovery = finalizations[0].session_transport_recovery.as_ref();
        assert_eq!(
            recovery.map(|value| (value.provider.as_str(), value.failed_transport.as_str())),
            expected_recovery,
        );
    });
}

struct NativeTranslationFactsProvider;

#[async_trait]
impl Provider for NativeTranslationFactsProvider {
    fn name(&self) -> &'static str {
        "xai"
    }

    fn catalog_generation(&self) -> ProviderCatalogGeneration {
        ProviderCatalogGeneration::default()
    }

    async fn query_model_capabilities(
        &self,
    ) -> Result<Vec<ProviderModelCapabilities>, ProviderError> {
        Ok(Vec::new())
    }

    async fn execute(
        self: Arc<Self>,
        request: ProviderRequest,
        _: AttemptContext,
    ) -> Result<ProviderStream, ProviderError> {
        let candidate = request.candidate();
        let response = ResponseMeta::new("response-translated-facts", "gpt-start");
        let event = |event_type: &str, body: Value, facts: Vec<GatewayEvent>| {
            ProviderEvent::canonical_with_wire(
                facts,
                ProtocolWireEvent::json("xai", Some(event_type.to_owned()), body).unwrap(),
            )
        };
        let events = futures::stream::iter([
            Ok(event(
                "response.created",
                json!({"type":"response.created"}),
                vec![GatewayEvent::Started(response.clone())],
            )),
            Ok(event(
                "response.usage",
                json!({"type":"response.usage","drop":true}),
                vec![GatewayEvent::Usage(Usage {
                    input_tokens: Some(9),
                    output_tokens: Some(4),
                    total_tokens: Some(13),
                    ..Usage::default()
                })],
            )),
            Ok(event(
                "response.completed",
                json!({"type":"response.completed"}),
                vec![GatewayEvent::Completed(response)],
            )),
        ]);
        let metadata = ProviderCallMetadata::new(
            candidate.provider().clone(),
            candidate.upstream_model().unwrap().clone(),
            ProviderAccountId::new("acct_xai").unwrap(),
            UpstreamTransport::new("http_sse").unwrap(),
        );
        Ok(ProviderStream::new(metadata, events, ())
            .with_native_response_translator(TestNativeResponseTranslator))
    }
}

#[test]
fn response_translation_zero_output_preserves_canonical_usage_and_finalization() {
    block_on(async {
        let provider_index =
            ProviderRegistry::new([Arc::new(NativeTranslationFactsProvider) as Arc<dyn Provider>])
                .unwrap();
        let generation = super::extensions::reference("translated-facts");
        let store = Arc::new(TrackingExecutionStore::default());
        let service = DefaultExecutionService::new(
            RuntimeSnapshotHandle::new(request_policy_snapshot(
                generation,
                &[ProviderKind::new("xai").unwrap()],
            )),
            store.clone(),
            provider_index.clone(),
            Arc::new(Admissions::default()),
            Arc::new(UnusedContinuation),
            Arc::new(RecordingClientApiKeyUsage::default()),
            Arc::new(crate::RecordingDiagnostics::default()),
        );

        let mut started = service
            .start(request(&service, ClientTransport::HttpJson))
            .await
            .unwrap();
        let events = started.session.collect_uncommitted().await.unwrap();
        assert_eq!(events.len(), 3);
        let usage = events
            .iter()
            .filter(|event| event.wire_event().is_none())
            .flat_map(ProviderEvent::canonical_facts)
            .find_map(|fact| match fact {
                GatewayEvent::Usage(usage) => Some(usage),
                _ => None,
            })
            .expect("wire-filtered Usage must remain client-visible");
        assert_eq!(usage.total_tokens, Some(13));
        assert_eq!(
            events
                .iter()
                .flat_map(ProviderEvent::canonical_facts)
                .filter(|fact| matches!(fact, GatewayEvent::Completed(_)))
                .count(),
            1
        );

        started.session.commit_downstream(Some(200)).await.unwrap();
        started.session.detach_finalize().await;
        let finalizations = store.finalizations.lock().unwrap();
        assert_eq!(finalizations.len(), 1);
        assert_eq!(finalizations[0].usage, usage.clone());
    });
}

#[derive(Default)]
struct FailingNativeResponseTranslator {
    translated: bool,
}

impl NativeResponseTranslator for FailingNativeResponseTranslator {
    fn source_protocol(&self) -> &str {
        "xai"
    }

    fn target_protocol(&self) -> &str {
        "openai"
    }

    fn translate(
        &mut self,
        event: &ProtocolWireEvent,
    ) -> Result<Vec<ProtocolWireEvent>, ProviderError> {
        if self.translated {
            return Err(ProviderError::new(
                ProviderErrorKind::Protocol,
                UpstreamSendState::Sent,
            ));
        }
        self.translated = true;
        Ok(vec![
            ProtocolWireEvent::json(
                "openai",
                event.event_type().map(str::to_owned),
                event.data().clone(),
            )
            .unwrap(),
        ])
    }
}

struct FailingNativeResponseProvider {
    calls: Arc<AtomicUsize>,
    lease: Arc<()>,
}

#[async_trait]
impl Provider for FailingNativeResponseProvider {
    fn name(&self) -> &'static str {
        "xai"
    }

    fn catalog_generation(&self) -> ProviderCatalogGeneration {
        ProviderCatalogGeneration::default()
    }

    async fn query_model_capabilities(
        &self,
    ) -> Result<Vec<ProviderModelCapabilities>, ProviderError> {
        Ok(Vec::new())
    }

    async fn execute(
        self: Arc<Self>,
        request: ProviderRequest,
        _: AttemptContext,
    ) -> Result<ProviderStream, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let candidate = request.candidate();
        let response = ResponseMeta::new("response-native-failure", "gpt-start");
        let event = |event_type: &str, fact| {
            ProviderEvent::canonical_with_wire(
                vec![fact],
                ProtocolWireEvent::json(
                    "xai",
                    Some(event_type.to_owned()),
                    json!({"type": event_type}),
                )
                .unwrap(),
            )
        };
        let metadata = ProviderCallMetadata::new(
            candidate.provider().clone(),
            candidate.upstream_model().unwrap().clone(),
            ProviderAccountId::new("acct_xai").unwrap(),
            UpstreamTransport::new("websocket").unwrap(),
        );
        Ok(ProviderStream::new(
            metadata,
            futures::stream::iter([
                Ok(event(
                    "response.created",
                    GatewayEvent::Started(response.clone()),
                )),
                Ok(event(
                    "response.completed",
                    GatewayEvent::Completed(response),
                )),
            ]),
            Arc::clone(&self.lease),
        )
        .with_native_response_translator(FailingNativeResponseTranslator::default()))
    }
}

#[test]
fn native_response_failure_after_downstream_commit_is_not_replayed() {
    block_on(async {
        let calls = Arc::new(AtomicUsize::new(0));
        let lease = Arc::new(());
        let provider_index = ProviderRegistry::new([Arc::new(FailingNativeResponseProvider {
            calls: Arc::clone(&calls),
            lease: Arc::clone(&lease),
        }) as Arc<dyn Provider>])
        .unwrap();
        let generation = super::extensions::reference("native-response-failure");
        let service = DefaultExecutionService::new(
            RuntimeSnapshotHandle::new(request_policy_snapshot(
                generation,
                &[ProviderKind::new("xai").unwrap()],
            )),
            Arc::new(TrackingExecutionStore::default()),
            provider_index.clone(),
            Arc::new(Admissions::default()),
            Arc::new(UnusedContinuation),
            Arc::new(RecordingClientApiKeyUsage::default()),
            Arc::new(crate::RecordingDiagnostics::default()),
        );

        let mut started = service
            .start(request(&service, ClientTransport::HttpSse))
            .await
            .unwrap();
        let first = started.session.next_event().await.unwrap().unwrap();
        assert_eq!(
            first.commit_requirement(),
            CommitRequirement::CommitBeforeDelivery
        );
        assert!(first.into_provider_events().iter().all(|event| {
            event
                .wire_event()
                .is_some_and(|wire| wire.protocol() == "openai")
        }));
        started.session.commit_downstream(Some(200)).await.unwrap();

        let active_refs = Arc::strong_count(&lease);
        let error = started.session.next_event().await.unwrap_err();
        assert!(matches!(
            error,
            EngineError::Provider(ref error)
                if error.kind() == ProviderErrorKind::Protocol
                    && error.send_state() == UpstreamSendState::Sent
        ));
        assert_eq!(Arc::strong_count(&lease), active_refs - 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        started.session.detach_finalize().await;
    });
}

#[test]
fn model_routing_policy_selects_native_provider() {
    block_on(async {
        let target = "xai";
        let openai = Arc::new(ObservationProvider {
            name: "openai",
            behavior: ObservationProviderBehavior::CompleteWithUsage,
            calls: AtomicUsize::new(0),
        });
        let selected = Arc::new(ObservationProvider {
            name: target,
            behavior: ObservationProviderBehavior::CompleteWithUsage,
            calls: AtomicUsize::new(0),
        });
        let provider_index = ProviderRegistry::new([
            openai.clone() as Arc<dyn Provider>,
            selected.clone() as Arc<dyn Provider>,
        ])
        .unwrap();
        let generation = super::extensions::reference(&format!("route-{target}"));
        let policy_index = RequestPolicyExtensionIndex::default();
        let policy = Arc::new(FixedRoutingPolicy {
            decision: Ok(ModelRouteDecision::Route {
                provider: Some(ProviderKind::new(target).unwrap()),
                model: None,
            }),
            inputs: Mutex::new(Vec::new()),
        });
        let _owner = policy_index
            .register(generation.id().clone(), policy.clone())
            .unwrap();
        let providers = [
            ProviderKind::new("openai").unwrap(),
            ProviderKind::new(target).unwrap(),
        ];
        let service = DefaultExecutionService::new(
            RuntimeSnapshotHandle::new(request_policy_snapshot(generation, &providers)),
            Arc::new(TrackingExecutionStore::default()),
            provider_index.clone(),
            Arc::new(Admissions::default()),
            Arc::new(UnusedContinuation),
            Arc::new(RecordingClientApiKeyUsage::default()),
            Arc::new(crate::RecordingDiagnostics::default()),
        )
        .with_request_policies(policy_index);
        let mut started = service
            .start(request(&service, ClientTransport::HttpJson))
            .await
            .unwrap();
        started.session.collect_uncommitted().await.unwrap();
        started.session.detach_finalize().await;
        assert_eq!(openai.calls.load(Ordering::SeqCst), 0);
        assert_eq!(selected.calls.load(Ordering::SeqCst), 1);
        let inputs = policy.inputs.lock().unwrap();
        assert_eq!(inputs.len(), 1);
        assert_eq!(inputs[0].scope().client_key_id.as_str(), "key_start_test");
        assert_eq!(
            inputs[0]
                .available_providers()
                .iter()
                .map(ProviderKind::as_str)
                .collect::<BTreeSet<_>>(),
            BTreeSet::from(["openai", target])
        );
    });
}

#[test]
fn model_routing_rejection_and_faults_stop_before_provider_execution() {
    for (decision, kind) in [
        (
            Ok(ModelRouteDecision::Reject),
            GatewayErrorKind::PolicyDenied,
        ),
        (Err(RequestPolicyFault), GatewayErrorKind::Internal),
        (
            Ok(ModelRouteDecision::Route {
                provider: None,
                model: None,
            }),
            GatewayErrorKind::Internal,
        ),
        (
            Ok(ModelRouteDecision::Route {
                provider: Some(ProviderKind::new("xai").unwrap()),
                model: None,
            }),
            GatewayErrorKind::PolicyDenied,
        ),
    ] {
        block_on(async {
            let provider = Arc::new(ObservationProvider {
                name: "openai",
                behavior: ObservationProviderBehavior::CompleteWithUsage,
                calls: AtomicUsize::new(0),
            });
            let provider_index =
                ProviderRegistry::new([provider.clone() as Arc<dyn Provider>]).unwrap();
            let generation = super::extensions::reference("route-reject");
            let policy_index = RequestPolicyExtensionIndex::default();
            let policy: Arc<dyn RequestPolicyPlan> = Arc::new(FixedRoutingPolicy {
                decision,
                inputs: Mutex::new(Vec::new()),
            });
            let _owner = policy_index
                .register(generation.id().clone(), policy)
                .unwrap();
            let admissions = Arc::new(Admissions::default());
            let budget = Arc::new(Budget {
                active: admissions.active.clone(),
                ..Default::default()
            });
            let service = DefaultExecutionService::new(
                RuntimeSnapshotHandle::new(request_policy_snapshot(
                    generation,
                    &[ProviderKind::new("openai").unwrap()],
                )),
                Arc::new(TrackingExecutionStore::default()),
                provider_index.clone(),
                admissions.clone(),
                Arc::new(UnusedContinuation),
                Arc::new(RecordingClientApiKeyUsage::default()),
                Arc::new(crate::RecordingDiagnostics::default()),
            )
            .with_request_policies(policy_index)
            .with_budget(budget.clone());
            assert!(matches!(
                service.start(request(&service, ClientTransport::HttpJson)).await,
                Err(error) if error.kind() == kind
            ));
            assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
            assert_eq!(admissions.limits.lock().unwrap().len(), 1);
            assert_eq!(admissions.releases.load(Ordering::SeqCst), 1);
            let charges = budget.charges.lock().unwrap();
            assert_eq!(charges.len(), 1);
            assert_eq!(charges[0].amount_usd, Decimal::ZERO);
        });
    }
}

#[test]
fn model_routing_cannot_expand_the_frozen_key_model_scope() {
    block_on(async {
        let kind = ProviderKind::new("openai").unwrap();
        let provider = Arc::new(ObservationProvider {
            name: "openai",
            behavior: ObservationProviderBehavior::CompleteWithUsage,
            calls: AtomicUsize::new(0),
        });
        let provider_index =
            ProviderRegistry::new([provider.clone() as Arc<dyn Provider>]).unwrap();
        let generation = super::extensions::reference("route-model-scope");
        let policy_index = RequestPolicyExtensionIndex::default();
        let policy: Arc<dyn RequestPolicyPlan> = Arc::new(FixedRoutingPolicy {
            decision: Ok(ModelRouteDecision::Route {
                provider: None,
                model: Some(PublicModelId::new("gpt-blocked").unwrap()),
            }),
            inputs: Mutex::new(Vec::new()),
        });
        let _owner = policy_index
            .register(generation.id().clone(), policy)
            .unwrap();
        let directory = Arc::new(RuntimeAccountDirectory::new(BTreeMap::from([(
            ProviderAccountId::new("acct_openai").unwrap(),
            RuntimeAccount::new(kind.clone(), BTreeSet::new()).with_model_access(
                AccountModelAccess::new(
                    AccountModelAccessMode::Allowlist,
                    vec!["gpt-start".to_owned()],
                )
                .unwrap(),
            ),
        )])));
        let capabilities =
            ModelCapabilities::new(BTreeSet::from([OperationKind::Generate]), Some(16_000));
        let snapshot = RuntimeSnapshot::new(
            ConfigRevision::new(1).unwrap(),
            gateway_core::settings::SettingsValues::new(2, "smart", Default::default(), None, None),
            vec![kind.clone()],
            ["gpt-start", "gpt-blocked"]
                .into_iter()
                .map(|model| {
                    ProviderModel::new(
                        kind.clone(),
                        UpstreamModelId::new(model).unwrap(),
                        capabilities.clone(),
                    )
                })
                .collect(),
            vec![ClientPolicy::new(
                ClientApiKeyId::new("key_start_test").unwrap(),
                PlaintextClientApiKey::new("sk_start_test").unwrap(),
                Arc::new(FrozenAccountScope::new(
                    Arc::clone(&directory),
                    ClientRoutingScope::all_accounts(),
                )),
                true,
                RateLimits::unlimited(),
            )],
        )
        .unwrap()
        .with_account_directory(directory)
        .with_extensions(Some(generation));
        let service = DefaultExecutionService::new(
            RuntimeSnapshotHandle::new(snapshot),
            Arc::new(TrackingExecutionStore::default()),
            provider_index.clone(),
            Arc::new(Admissions::default()),
            Arc::new(UnusedContinuation),
            Arc::new(RecordingClientApiKeyUsage::default()),
            Arc::new(crate::RecordingDiagnostics::default()),
        )
        .with_request_policies(policy_index);

        assert!(matches!(
            service.start(request(&service, ClientTransport::HttpJson)).await,
            Err(error) if error.kind() == GatewayErrorKind::NoAvailableProvider
        ));
        assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    });
}

#[derive(Debug, Default)]
struct RejectingSchedulerPolicy {
    inputs: Mutex<Vec<AccountScheduleInput>>,
}

impl RequestPolicyPlan for RejectingSchedulerPolicy {
    fn route_model(
        &self,
        input: ModelRouteInput,
    ) -> BoxFuture<'static, Result<ModelRouteDecision, RequestPolicyFault>> {
        input
            .scope()
            .extensions
            .trace()
            .record("fixture.route", Value::Null);
        Box::pin(async { Ok(ModelRouteDecision::Unhandled) })
    }

    fn schedule_account(
        &self,
        input: AccountScheduleInput,
    ) -> BoxFuture<'static, Result<AccountScheduleDecision, RequestPolicyFault>> {
        input
            .scope()
            .extensions
            .trace()
            .record("fixture.schedule", Value::Null);
        self.inputs.lock().unwrap().push(input);
        Box::pin(async { Ok(AccountScheduleDecision::Reject) })
    }
}

struct PolicySelectingProvider;

#[async_trait]
impl Provider for PolicySelectingProvider {
    fn name(&self) -> &'static str {
        "openai"
    }

    fn catalog_generation(&self) -> ProviderCatalogGeneration {
        ProviderCatalogGeneration::default()
    }

    async fn query_model_capabilities(
        &self,
    ) -> Result<Vec<ProviderModelCapabilities>, ProviderError> {
        Ok(Vec::new())
    }

    async fn execute(
        self: Arc<Self>,
        request: ProviderRequest,
        attempt: AttemptContext,
    ) -> Result<ProviderStream, ProviderError> {
        let account = ProviderAccount::new(
            ProviderAccountId::new("acct_openai").unwrap(),
            ProviderKind::new("openai").unwrap(),
            "scheduler test".to_owned(),
            None,
            "test".to_owned(),
            CredentialRevision::new(1).unwrap(),
            None,
        )
        .with_account_facts(
            true,
            CredentialState::Ready,
            QuotaState::unknown(),
            None,
            None,
        )
        .with_scheduling(None, AccountWeight::new(100).unwrap());
        let candidates = [AccountCandidate {
            inherited_concurrency: None,
            planned_weekly_reset: None,
            account,
            signals: AccountRuntimeSignals {
                in_flight: 0,
                recent_requests: 0,
                last_started_at: None,
                quota_reset_at: None,
                shift_usage: None,
                quota_reset_windows: None,
                quota_remaining_rank: None,
                cooldown: None,
                failure_rate_basis_points: None,
                first_output_latency_ms: None,
            },
        }];
        let mut selection = AccountSelectionContext::new(
            attempt.account_selection_policy(),
            AccountEligibilityPolicy::Enforce,
        );
        selection.excluded_accounts = attempt.excluded_accounts().clone();
        selection.preferred_account = attempt.required_account().cloned();
        selection.preferred_account_overrides_weight = true;
        selection.account_scope = attempt.account_scope().cloned();
        match attempt
            .request_policy_context()
            .expect("scheduler is registered")
            .select_account(
                attempt.attempt_index(),
                request.candidate().provider(),
                request
                    .candidate()
                    .upstream_model()
                    .map(UpstreamModelId::as_str),
                &candidates,
                &mut selection,
                Default::default(),
            )
            .await
        {
            Err(AccountPolicyError::Rejected | AccountPolicyError::Filtered) => {
                Err(ProviderError::new(
                    ProviderErrorKind::RequestPolicyDenied,
                    UpstreamSendState::NotSent,
                ))
            }
            Err(AccountPolicyError::Fault | AccountPolicyError::StaleCandidate) => Err(
                ProviderError::new(ProviderErrorKind::Unavailable, UpstreamSendState::NotSent),
            ),
            Ok(_) => panic!("rejecting scheduler unexpectedly selected an account"),
        }
    }
}

#[test]
fn scheduler_reject_is_a_terminal_policy_rejection_before_upstream_send() {
    block_on(async {
        let provider_index =
            ProviderRegistry::new([Arc::new(PolicySelectingProvider) as Arc<dyn Provider>])
                .unwrap();
        let generation = super::extensions::reference("schedule-reject");
        let policy_index = RequestPolicyExtensionIndex::default();
        let policy = Arc::new(RejectingSchedulerPolicy::default());
        let _policy_owner = policy_index
            .register(generation.id().clone(), policy.clone())
            .unwrap();
        let observer_index = RequestObserverExtensionIndex::default();
        let observer = Arc::new(RecordingRequestObserver::default());
        let _observer_owner = observer_index
            .register(generation.id().clone(), observer.clone())
            .unwrap();
        let service = DefaultExecutionService::new(
            RuntimeSnapshotHandle::new(request_policy_snapshot(
                generation,
                &[ProviderKind::new("openai").unwrap()],
            )),
            Arc::new(TrackingExecutionStore::default()),
            provider_index.clone(),
            Arc::new(Admissions::default()),
            Arc::new(UnusedContinuation),
            Arc::new(RecordingClientApiKeyUsage::default()),
            Arc::new(crate::RecordingDiagnostics::default()),
        )
        .with_request_policies(policy_index)
        .with_request_observers(observer_index);
        let mut started = service
            .start(request(&service, ClientTransport::HttpJson))
            .await
            .unwrap();
        let error = started.session.collect_uncommitted().await.unwrap_err();
        let provider_error = match error {
            EngineError::Provider(error) => error,
            error => panic!("unexpected engine error: {error:?}"),
        };
        assert_eq!(
            provider_error.kind(),
            ProviderErrorKind::RequestPolicyDenied
        );
        assert_eq!(provider_error.send_state(), UpstreamSendState::NotSent);
        assert_eq!(
            GatewayError::from_provider(&provider_error).kind(),
            GatewayErrorKind::PolicyDenied
        );
        let trace = started.session.trace();
        started.session.detach_finalize().await;
        let observations = observer.observations.lock().unwrap();
        assert_eq!(observations.len(), 1);
        assert_eq!(
            observations[0].outcome(),
            RequestObservationOutcome::Rejected
        );
        assert_eq!(observations[0].send_state(), UpstreamSendState::NotSent);
        assert_eq!(
            observations[0].attempt_count(),
            0,
            "调度拒绝发生在 ProviderStream/上游 attempt 持久化前"
        );
        assert_eq!(policy.inputs.lock().unwrap().len(), 1);
        let trace = trace.snapshot().unwrap();
        let events = trace["events"].as_array().unwrap();
        assert_eq!(events[0]["stage"], "fixture.route");
        assert_eq!(events[0]["attemptIndex"], 0);
        assert!(
            events
                .iter()
                .any(|event| event["stage"] == "fixture.schedule" && event["attemptIndex"] == 1)
        );
    });
}

fn known_charge() -> Decimal {
    "1.25".parse().unwrap()
}

#[derive(Clone, Copy)]
enum ObservationProviderBehavior {
    CompleteWithUsage,
    RetryableFailure,
    CapacityFailure,
}

struct ObservationProvider {
    name: &'static str,
    behavior: ObservationProviderBehavior,
    calls: AtomicUsize,
}

#[async_trait]
impl Provider for ObservationProvider {
    fn name(&self) -> &'static str {
        self.name
    }

    fn catalog_generation(&self) -> ProviderCatalogGeneration {
        ProviderCatalogGeneration::default()
    }

    async fn query_model_capabilities(
        &self,
    ) -> Result<Vec<ProviderModelCapabilities>, ProviderError> {
        Ok(Vec::new())
    }

    async fn execute(
        self: Arc<Self>,
        request: ProviderRequest,
        _: AttemptContext,
    ) -> Result<ProviderStream, ProviderError> {
        let call_index = self.calls.fetch_add(1, Ordering::SeqCst);
        match self.behavior {
            ObservationProviderBehavior::CompleteWithUsage => {
                let candidate = request.candidate();
                let metadata = ProviderCallMetadata::new(
                    candidate.provider().clone(),
                    candidate.upstream_model().unwrap().clone(),
                    ProviderAccountId::new(format!("acct_{}", self.name)).unwrap(),
                    UpstreamTransport::new("http_sse").unwrap(),
                );
                let response = ResponseMeta::new("response-observed", "gpt-start");
                let mut started: ProviderEvent = GatewayEvent::Started(response.clone()).into();
                started.attach_observation(
                    gateway_core::event::ProviderResponseObservation::new(
                        UpstreamTransport::new("http_sse").unwrap(),
                    )
                    .with_service_tier_if_valid("priority"),
                );
                Ok(ProviderStream::new(
                    metadata,
                    futures::stream::iter([
                        Ok(started),
                        Ok(GatewayEvent::Usage(Usage {
                            input_tokens: Some(11),
                            output_tokens: Some(7),
                            total_tokens: Some(18),
                            ..Usage::default()
                        })
                        .into()),
                        Ok(GatewayEvent::ProviderCost(
                            ProviderReportedCost::from_usd_ticks(123_000_000).unwrap(),
                        )
                        .into()),
                        Ok(GatewayEvent::Completed(response).into()),
                    ]),
                    (),
                ))
            }
            ObservationProviderBehavior::CapacityFailure => Err(ProviderError::new(
                ProviderErrorKind::NoEligibleAccount,
                UpstreamSendState::NotSent,
            )),
            ObservationProviderBehavior::RetryableFailure => {
                if call_index > 0 {
                    return Err(ProviderError::new(
                        ProviderErrorKind::NoEligibleAccount,
                        UpstreamSendState::NotSent,
                    ));
                }
                let candidate = request.candidate();
                let metadata = ProviderCallMetadata::new(
                    candidate.provider().clone(),
                    candidate.upstream_model().unwrap().clone(),
                    ProviderAccountId::new(format!("acct_{}", self.name)).unwrap(),
                    UpstreamTransport::new("http_sse").unwrap(),
                );
                let error =
                    ProviderError::new(ProviderErrorKind::Transport, UpstreamSendState::NotSent)
                        .with_status(503)
                        .with_retry_after(Duration::from_millis(750))
                        .with_pre_delivery_retry();
                Ok(ProviderStream::new(
                    metadata,
                    futures::stream::iter([Err(error)]),
                    (),
                ))
            }
        }
    }
}

#[derive(Default)]
struct RecordingRequestObserver {
    observations: Mutex<Vec<RequestObservation>>,
    websocket_observations: Mutex<Vec<(String, bool)>>,
}

impl RequestObserverPlan for RecordingRequestObserver {
    fn dispatch_websocket_response(
        &self,
        generation: &ExtensionSetReference,
        observation: WebSocketResponseObservation<'_>,
    ) {
        assert!(generation.is_ready());
        observation
            .extension_scope()
            .trace()
            .record("fixture.websocket", Value::Null);
        let wire = observation.wire();
        self.websocket_observations.lock().unwrap().push((
            wire.protocol().to_owned(),
            wire.data().get("native_translated").is_some(),
        ));
    }

    fn dispatch(&self, generation: ExtensionSetReference, observation: RequestObservation) {
        assert!(generation.is_ready());
        self.observations.lock().unwrap().push(observation);
    }
}

fn fallback_observation_snapshot(reference: ExtensionSetReference) -> RuntimeSnapshot {
    let providers = [
        ProviderKind::new("openai").unwrap(),
        ProviderKind::new("xai").unwrap(),
    ];
    let enabled_group = AccountGroupId::new("grp_11111111111111111111111111111111").unwrap();
    let disabled_group = AccountGroupId::new("grp_22222222222222222222222222222222").unwrap();
    let directory = Arc::new(RuntimeAccountDirectory::new(
        providers
            .iter()
            .map(|provider| {
                (
                    ProviderAccountId::new(format!("acct_{}", provider.as_str())).unwrap(),
                    RuntimeAccount::new(provider.clone(), BTreeSet::from([enabled_group.clone()])),
                )
            })
            .collect(),
    ));
    let capabilities =
        ModelCapabilities::new(BTreeSet::from([OperationKind::Generate]), Some(16_000));
    RuntimeSnapshot::new(
        ConfigRevision::new(1).unwrap(),
        gateway_core::settings::SettingsValues::new(2, "smart", Default::default(), None, None),
        providers.to_vec(),
        providers
            .iter()
            .map(|provider| {
                ProviderModel::new(
                    provider.clone(),
                    UpstreamModelId::new("gpt-start").unwrap(),
                    capabilities.clone(),
                )
            })
            .collect(),
        vec![ClientPolicy::new(
            ClientApiKeyId::new("key_start_test").unwrap(),
            PlaintextClientApiKey::new("sk_start_test").unwrap(),
            Arc::new(FrozenAccountScope::new(
                Arc::clone(&directory),
                ClientRoutingScope::restricted(
                    vec![
                        RoutingGroupSnapshot::new(enabled_group.clone(), "Enabled".to_owned()),
                        RoutingGroupSnapshot::new(disabled_group, "Disabled".to_owned()),
                    ],
                    BTreeSet::from([enabled_group]),
                    BTreeSet::from(providers),
                )
                .unwrap(),
            )),
            true,
            RateLimits::unlimited(),
        )],
    )
    .unwrap()
    .with_account_directory(directory)
    .with_extensions(Some(reference))
}

fn observation_service(
    behavior: ObservationProviderBehavior,
    reject_budget: bool,
) -> (
    DefaultExecutionService,
    Arc<RecordingRequestObserver>,
    Arc<dyn RequestObserverPlan>,
) {
    let openai = Arc::new(ObservationProvider {
        name: "openai",
        behavior,
        calls: AtomicUsize::new(0),
    });
    let xai = Arc::new(ObservationProvider {
        name: "xai",
        behavior: ObservationProviderBehavior::CapacityFailure,
        calls: AtomicUsize::new(0),
    });
    let providers =
        ProviderRegistry::new([openai as Arc<dyn Provider>, xai as Arc<dyn Provider>]).unwrap();
    let generation = super::extensions::reference("observer-terminal");
    let observer_index = RequestObserverExtensionIndex::default();
    let observer = Arc::new(RecordingRequestObserver::default());
    let owner = observer_index
        .register(generation.id().clone(), observer.clone())
        .unwrap();
    let admissions = Arc::new(Admissions::default());
    let budget = Arc::new(Budget {
        reject: reject_budget,
        active: admissions.active.clone(),
        ..Budget::default()
    });
    let service = DefaultExecutionService::new(
        RuntimeSnapshotHandle::new(fallback_observation_snapshot(generation)),
        Arc::new(TrackingExecutionStore::default()),
        providers,
        admissions,
        Arc::new(UnusedContinuation),
        Arc::new(RecordingClientApiKeyUsage::default()),
        Arc::new(crate::RecordingDiagnostics::default()),
    )
    .with_budget(budget)
    .with_request_observers(observer_index);
    (service, observer, owner)
}

#[test]
fn fallback_exhaustion_observation_uses_the_last_actual_provider_not_the_candidate_cursor() {
    block_on(async {
        let openai = Arc::new(ObservationProvider {
            name: "openai",
            behavior: ObservationProviderBehavior::RetryableFailure,
            calls: AtomicUsize::new(0),
        });
        let xai = Arc::new(ObservationProvider {
            name: "xai",
            behavior: ObservationProviderBehavior::CapacityFailure,
            calls: AtomicUsize::new(0),
        });
        let providers = ProviderRegistry::new([
            openai.clone() as Arc<dyn Provider>,
            xai.clone() as Arc<dyn Provider>,
        ])
        .unwrap();
        let generation = super::extensions::reference("observer-fallback");
        let observer_index = RequestObserverExtensionIndex::default();
        let observer = Arc::new(RecordingRequestObserver::default());
        let _observer_owner = observer_index
            .register(generation.id().clone(), observer.clone())
            .unwrap();
        let service = DefaultExecutionService::new(
            RuntimeSnapshotHandle::new(fallback_observation_snapshot(generation)),
            Arc::new(TrackingExecutionStore::default()),
            providers,
            Arc::new(Admissions::default()),
            Arc::new(UnusedContinuation),
            Arc::new(RecordingClientApiKeyUsage::default()),
            Arc::new(crate::RecordingDiagnostics::default()),
        )
        .with_request_observers(observer_index);
        let mut started = service
            .start(request(&service, ClientTransport::HttpJson))
            .await
            .unwrap();
        assert!(matches!(
            started.session.collect_uncommitted().await,
            Err(EngineError::Provider(error))
                if error.kind() == ProviderErrorKind::Transport
        ));
        started.session.detach_finalize().await;

        assert_eq!(openai.calls.load(Ordering::SeqCst), 2);
        assert_eq!(xai.calls.load(Ordering::SeqCst), 1);
        let observations = observer.observations.lock().unwrap();
        assert_eq!(observations.len(), 1);
        assert_eq!(
            observations[0].provider().map(ProviderKind::as_str),
            Some("openai"),
            "第二候选的容量拒绝不能覆盖最后一次真实 attempt 的 Provider"
        );
        assert_eq!(observations[0].outcome(), RequestObservationOutcome::Failed);
        assert_eq!(observations[0].upstream_status_code(), Some(503));
        assert_eq!(observations[0].retry_after_ms(), Some(750));
        assert_observation_scope(&observations[0]);
    });
}

#[test]
fn routing_external_effect_stops_a_not_sent_provider_retry() {
    block_on(async {
        let openai = Arc::new(ObservationProvider {
            name: "openai",
            behavior: ObservationProviderBehavior::RetryableFailure,
            calls: AtomicUsize::new(0),
        });
        let xai = Arc::new(ObservationProvider {
            name: "xai",
            behavior: ObservationProviderBehavior::CompleteWithUsage,
            calls: AtomicUsize::new(0),
        });
        let providers = ProviderRegistry::new([
            openai.clone() as Arc<dyn Provider>,
            xai.clone() as Arc<dyn Provider>,
        ])
        .unwrap();
        let generation = super::extensions::reference("routing-effect");
        let policy_index = RequestPolicyExtensionIndex::default();
        let _policy_owner = policy_index
            .register(generation.id().clone(), Arc::new(EffectObservingPolicy))
            .unwrap();
        let observer_index = RequestObserverExtensionIndex::default();
        let observer = Arc::new(RecordingRequestObserver::default());
        let _observer_owner = observer_index
            .register(generation.id().clone(), observer.clone())
            .unwrap();
        let service = DefaultExecutionService::new(
            RuntimeSnapshotHandle::new(fallback_observation_snapshot(generation)),
            Arc::new(TrackingExecutionStore::default()),
            providers,
            Arc::new(Admissions::default()),
            Arc::new(UnusedContinuation),
            Arc::new(RecordingClientApiKeyUsage::default()),
            Arc::new(crate::RecordingDiagnostics::default()),
        )
        .with_request_policies(policy_index)
        .with_request_observers(observer_index);
        let mut started = service
            .start(request(&service, ClientTransport::HttpJson))
            .await
            .unwrap();
        assert!(matches!(
            started.session.collect_uncommitted().await,
            Err(EngineError::Provider(error))
                if error.kind() == ProviderErrorKind::Transport
        ));
        started.session.detach_finalize().await;

        assert_eq!(openai.calls.load(Ordering::SeqCst), 1);
        assert_eq!(xai.calls.load(Ordering::SeqCst), 0);
        let observations = observer.observations.lock().unwrap();
        assert_eq!(observations.len(), 1);
        assert_eq!(observations[0].send_state(), UpstreamSendState::Ambiguous);
        assert_eq!(observations[0].attempt_count(), 1);
    });
}

#[test]
fn final_observation_is_emitted_once_for_success_rejection_and_detached_cancellation() {
    block_on(async {
        let (service, observer, _owner) =
            observation_service(ObservationProviderBehavior::CompleteWithUsage, false);
        let mut started = service
            .start(request(&service, ClientTransport::HttpJson))
            .await
            .unwrap();
        assert_eq!(
            started.session.collect_uncommitted().await.unwrap().len(),
            4
        );
        started.session.commit_downstream(Some(200)).await.unwrap();
        started.session.detach_finalize().await;
        {
            let observations = observer.observations.lock().unwrap();
            assert_eq!(observations.len(), 1);
            assert_eq!(
                observations[0].account_id().map(ProviderAccountId::as_str),
                Some("acct_openai")
            );
            assert_eq!(
                observations[0]
                    .upstream_model()
                    .map(UpstreamModelId::as_str),
                Some("gpt-start")
            );
            assert_eq!(observations[0].service_tier(), Some("priority"));
            assert_eq!(
                observations[0].outcome(),
                RequestObservationOutcome::Succeeded
            );
            assert_eq!(observations[0].usage().total_tokens, Some(18));
            assert_eq!(observations[0].attempt_count(), 1);
            assert_eq!(observations[0].cost().status(), CostEstimateStatus::Known);
            assert_eq!(
                observations[0].cost().source(),
                CostSource::ProviderReported
            );
            assert_eq!(
                observations[0]
                    .cost()
                    .total()
                    .map(|money| money.amount().canonical()),
                Some("0.0123".to_owned())
            );
            assert!(observations[0].timings().latency_ms.is_some());
            assert_observation_scope(&observations[0]);
        }

        let (service, observer, _owner) =
            observation_service(ObservationProviderBehavior::CompleteWithUsage, true);
        assert!(matches!(
            service.start(request(&service, ClientTransport::HttpJson)).await,
            Err(error) if error.kind() == GatewayErrorKind::BudgetExhausted
        ));
        {
            let observations = observer.observations.lock().unwrap();
            assert_eq!(observations.len(), 1);
            assert_eq!(
                observations[0].outcome(),
                RequestObservationOutcome::Rejected
            );
            assert!(observations[0].provider().is_none());
            assert_eq!(observations[0].attempt_count(), 0);
            assert_observation_scope(&observations[0]);
        }

        let (service, observer, _owner) =
            observation_service(ObservationProviderBehavior::CompleteWithUsage, false);
        let started = service
            .start(request(&service, ClientTransport::HttpJson))
            .await
            .unwrap();
        started.session.detach_finalize().await;
        let observations = observer.observations.lock().unwrap();
        assert_eq!(observations.len(), 1);
        assert_eq!(
            observations[0].outcome(),
            RequestObservationOutcome::Cancelled
        );
        assert!(observations[0].provider().is_none());
        assert_eq!(observations[0].attempt_count(), 0);
        assert_observation_scope(&observations[0]);
    });
}

fn assert_observation_scope(observation: &RequestObservation) {
    assert_eq!(observation.client_key_id().as_str(), "key_start_test");
    assert_eq!(
        observation
            .account_group_ids()
            .iter()
            .map(AccountGroupId::as_str)
            .collect::<Vec<_>>(),
        vec![
            "grp_11111111111111111111111111111111",
            "grp_22222222222222222222222222222222",
        ],
        "冻结观察范围必须保留禁用但已绑定的账号组"
    );
}

#[async_trait]
impl Provider for ChargedProvider {
    fn name(&self) -> &'static str {
        "openai"
    }

    fn catalog_generation(&self) -> ProviderCatalogGeneration {
        ProviderCatalogGeneration::default()
    }

    async fn query_model_capabilities(
        &self,
    ) -> Result<Vec<ProviderModelCapabilities>, ProviderError> {
        Ok(Vec::new())
    }

    async fn execute(
        self: Arc<Self>,
        request: ProviderRequest,
        context: AttemptContext,
    ) -> Result<ProviderStream, ProviderError> {
        let candidate = request.candidate();
        self.policies
            .lock()
            .unwrap()
            .push(context.fast_mode_for_account(
                &ProviderAccountId::new("acct_start").unwrap(),
                candidate.upstream_model().unwrap().as_str(),
            ));
        let metadata = ProviderCallMetadata::new(
            candidate.provider().clone(),
            candidate.upstream_model().unwrap().clone(),
            ProviderAccountId::new("acct_start").unwrap(),
            UpstreamTransport::new("websocket").unwrap(),
        );
        let response = ResponseMeta::new("resp_cleanup", "gpt-start");
        let terminal = if self.fail {
            Err(ProviderError::new(
                ProviderErrorKind::InvalidRequest,
                UpstreamSendState::Sent,
            ))
        } else {
            Ok(GatewayEvent::Completed(response.clone()).into())
        };
        let events: Vec<Result<ProviderEvent, ProviderError>> = vec![
            Ok(GatewayEvent::Started(response).into()),
            Ok(GatewayEvent::ProviderCost(
                ProviderReportedCost::from_usd_ticks(known_charge().scaled()).unwrap(),
            )
            .into()),
            terminal,
        ];
        Ok(ProviderStream::new(
            metadata,
            futures::stream::iter(events),
            (),
        ))
    }
}

fn charged_service(
    admissions: Arc<Admissions>,
    budget: Option<Arc<Budget>>,
    fail: bool,
) -> DefaultExecutionService {
    charged_service_with_diagnostics(
        admissions,
        budget,
        fail,
        Arc::new(crate::RecordingDiagnostics::default()),
    )
}

fn charged_service_with_diagnostics(
    admissions: Arc<Admissions>,
    budget: Option<Arc<Budget>>,
    fail: bool,
    diagnostics: Arc<crate::RecordingDiagnostics>,
) -> DefaultExecutionService {
    let service = DefaultExecutionService::new(
        RuntimeSnapshotHandle::new(start_snapshot()),
        Arc::new(TrackingExecutionStore::default()),
        ProviderRegistry::new([Arc::new(ChargedProvider {
            fail,
            ..Default::default()
        }) as Arc<dyn Provider>])
        .unwrap(),
        admissions,
        Arc::new(UnusedContinuation),
        Arc::new(RecordingClientApiKeyUsage::default()),
        diagnostics,
    );
    match budget {
        Some(budget) => service.with_budget(budget),
        None => service,
    }
}

async fn consume_charged_prefix(session: &mut dyn ExecutionSession) {
    let first = session.next_event().await.unwrap().unwrap();
    assert_eq!(
        first.commit_requirement(),
        CommitRequirement::CommitBeforeDelivery
    );
    session.commit_downstream(None).await.unwrap();
    let cost = session.next_event().await.unwrap().unwrap();
    assert_eq!(
        cost.commit_requirement(),
        CommitRequirement::AlreadyCommitted
    );
}

fn assert_cleanup_completed(admissions: &Admissions, budget: &Budget, request_id: &ModelRequestId) {
    assert!(!admissions.active.load(Ordering::SeqCst));
    assert_eq!(admissions.releases.load(Ordering::SeqCst), 1);
    assert_eq!(budget.settlements.load(Ordering::SeqCst), 1);
    let charges = budget.charges.lock().unwrap();
    assert_eq!(charges.len(), 1);
    assert_eq!(charges[0].request_id, *request_id);
    assert_eq!(charges[0].key_id.as_str(), "key_start_test");
    assert_eq!(charges[0].amount_usd, known_charge());
}

#[test]
fn drain_finishes_a_charged_stream_and_rejects_new_admission() {
    block_on(async {
        let admissions = Arc::new(Admissions::default());
        let budget = Arc::new(Budget {
            active: admissions.active.clone(),
            ..Default::default()
        });
        let service = charged_service(admissions.clone(), Some(budget.clone()), false);
        let mut started = service
            .start(request(&service, ClientTransport::HttpSse))
            .await
            .unwrap();
        consume_charged_prefix(started.session.as_mut()).await;

        let mut drain = std::pin::pin!(service.drain_executions());
        assert!(futures::poll!(drain.as_mut()).is_pending());
        let late = service
            .start(request(&service, ClientTransport::WebSocket))
            .await;
        assert!(matches!(late, Err(error) if error.kind() == GatewayErrorKind::Cancelled));
        assert!(started.session.next_event().await.unwrap().is_some());
        assert!(started.session.next_event().await.unwrap().is_none());
        assert!(started.session.is_finalized());
        started.session.detach_finalize().await;
        assert_cleanup_completed(&admissions, &budget, &started.request_id);
        assert!(futures::poll!(drain.as_mut()).is_ready());
    });
}

#[test]
fn shutdown_cancels_charged_execution_and_rejects_new_admission() {
    block_on(async {
        let admissions = Arc::new(Admissions::default());
        let budget = Arc::new(Budget {
            active: admissions.active.clone(),
            ..Default::default()
        });
        let service = charged_service(admissions.clone(), Some(budget.clone()), false);
        let transport = ClientTransport::HttpSse;
        let mut started = service.start(request(&service, transport)).await.unwrap();
        consume_charged_prefix(started.session.as_mut()).await;

        let mut shutdown = std::pin::pin!(service.shutdown_executions());
        assert!(futures::poll!(shutdown.as_mut()).is_pending());
        let late = service.start(request(&service, transport)).await;
        assert!(matches!(late, Err(error) if error.kind() == GatewayErrorKind::Cancelled));
        assert_eq!(admissions.limits.lock().unwrap().len(), 1);
        assert!(matches!(
            started.session.next_event().await,
            Err(EngineError::Cancelled)
        ));
        assert_cleanup_completed(&admissions, &budget, &started.request_id);
        drop(started);
        assert!(futures::poll!(shutdown.as_mut()).is_ready());
        assert!(futures::poll!(std::pin::pin!(service.shutdown_executions())).is_ready());
    });
}

#[test]
fn normal_completion_settles_known_charge_once_for_all_transports() {
    block_on(async {
        for transport in [
            ClientTransport::HttpJson,
            ClientTransport::HttpSse,
            ClientTransport::WebSocket,
        ] {
            let admissions = Arc::new(Admissions::default());
            let budget = Arc::new(Budget {
                active: admissions.active.clone(),
                ..Default::default()
            });
            let service = charged_service(admissions.clone(), Some(budget.clone()), false);
            let mut started = service.start(request(&service, transport)).await.unwrap();
            if transport == ClientTransport::HttpJson {
                assert_eq!(
                    started.session.collect_uncommitted().await.unwrap().len(),
                    3
                );
                assert!(!started.session.is_finalized());
                started.session.commit_downstream(Some(200)).await.unwrap();
            } else {
                consume_charged_prefix(started.session.as_mut()).await;
                assert!(started.session.next_event().await.unwrap().is_some());
            }
            assert!(started.session.next_event().await.unwrap().is_none());
            assert!(started.session.is_finalized());
            started.session.detach_finalize().await;
            assert_cleanup_completed(&admissions, &budget, &started.request_id);
        }
    });
}

#[test]
fn settlement_survives_cancelled_event_wait_and_resumes_without_restart() {
    block_on(async {
        for fail in [false, true] {
            let admissions = Arc::new(Admissions::default());
            let (release, gate) = oneshot::channel();
            let budget = Arc::new(Budget {
                active: admissions.active.clone(),
                settlement_gate: Mutex::new(Some(gate)),
                ..Default::default()
            });
            let service = charged_service(admissions.clone(), Some(budget.clone()), fail);
            let mut started = service
                .start(request(&service, ClientTransport::WebSocket))
                .await
                .unwrap();
            consume_charged_prefix(started.session.as_mut()).await;
            if !fail {
                assert!(started.session.next_event().await.unwrap().is_some());
            }
            for _ in 0..2 {
                let mut terminal = started.session.next_event();
                assert!(futures::poll!(terminal.as_mut()).is_pending());
                drop(terminal);
                assert!(!started.session.is_finalized());
                assert_eq!(budget.settlements.load(Ordering::SeqCst), 1);
                assert!(budget.charges.lock().unwrap().is_empty());
                assert_eq!(admissions.releases.load(Ordering::SeqCst), 0);
            }
            release
                .send(())
                .expect("the original settlement is still alive");
            assert!(started.session.next_event().await.unwrap().is_none());
            assert!(started.session.is_finalized());
            started.session.detach_finalize().await;
            assert_cleanup_completed(&admissions, &budget, &started.request_id);
        }
    });
}

#[test]
fn detached_cleanup_settles_cancelled_execution_and_resumes_existing_settlement() {
    block_on(async {
        for cancel_event_wait in [false, true] {
            let admissions = Arc::new(Admissions::default());
            let (release, gate) = oneshot::channel();
            let budget = Arc::new(Budget {
                active: admissions.active.clone(),
                settlement_gate: Mutex::new(Some(gate)),
                ..Default::default()
            });
            let service = charged_service(admissions.clone(), Some(budget.clone()), false);
            let mut started = service
                .start(request(&service, ClientTransport::WebSocket))
                .await
                .unwrap();
            consume_charged_prefix(started.session.as_mut()).await;
            if cancel_event_wait {
                started.session.cancel();
                let mut terminal = started.session.next_event();
                assert!(futures::poll!(terminal.as_mut()).is_pending());
                drop(terminal);
                assert!(!started.session.is_finalized());
            }
            let mut detached = started.session.detach_finalize();
            assert!(futures::poll!(detached.as_mut()).is_pending());
            assert_eq!(budget.settlements.load(Ordering::SeqCst), 1);
            assert_eq!(admissions.releases.load(Ordering::SeqCst), 0);
            release
                .send(())
                .expect("detached cleanup retains settlement");
            detached.await;
            assert_cleanup_completed(&admissions, &budget, &started.request_id);
        }
    });
}

#[test]
fn cancelled_release_resumes_without_repeating_settlement_with_or_without_budget() {
    block_on(async {
        for with_budget in [false, true] {
            let (release, gate) = oneshot::channel();
            let admissions = Arc::new(Admissions {
                release_gate: Mutex::new(Some(gate)),
                ..Default::default()
            });
            let budget = Arc::new(Budget {
                active: admissions.active.clone(),
                ..Default::default()
            });
            let service = charged_service(
                admissions.clone(),
                with_budget.then(|| budget.clone()),
                false,
            );
            let mut started = service
                .start(request(&service, ClientTransport::HttpSse))
                .await
                .unwrap();
            consume_charged_prefix(started.session.as_mut()).await;
            assert!(started.session.next_event().await.unwrap().is_some());
            let mut terminal = started.session.next_event();
            assert!(futures::poll!(terminal.as_mut()).is_pending());
            drop(terminal);
            assert!(!started.session.is_finalized());
            assert!(admissions.active.load(Ordering::SeqCst));
            assert_eq!(
                budget.settlements.load(Ordering::SeqCst),
                usize::from(with_budget)
            );
            let mut detached = started.session.detach_finalize();
            assert!(futures::poll!(detached.as_mut()).is_pending());
            assert_eq!(admissions.releases.load(Ordering::SeqCst), 1);
            release
                .send(())
                .expect("the original release is still alive");
            detached.await;
            if with_budget {
                assert_cleanup_completed(&admissions, &budget, &started.request_id);
            } else {
                assert!(!admissions.active.load(Ordering::SeqCst));
                assert_eq!(admissions.releases.load(Ordering::SeqCst), 1);
                assert!(budget.charges.lock().unwrap().is_empty());
            }
        }
    });
}

#[test]
fn cancelled_buffered_commit_keeps_settlement_for_detached_cleanup() {
    block_on(async {
        let admissions = Arc::new(Admissions::default());
        let (release, gate) = oneshot::channel();
        let budget = Arc::new(Budget {
            active: admissions.active.clone(),
            settlement_gate: Mutex::new(Some(gate)),
            ..Default::default()
        });
        let service = charged_service(admissions.clone(), Some(budget.clone()), false);
        let mut started = service
            .start(request(&service, ClientTransport::HttpJson))
            .await
            .unwrap();
        assert_eq!(
            started.session.collect_uncommitted().await.unwrap().len(),
            3
        );
        let mut commit = started.session.commit_downstream(Some(200));
        assert!(futures::poll!(commit.as_mut()).is_pending());
        drop(commit);
        assert!(!started.session.is_finalized());
        release
            .send(())
            .expect("buffered commit retains settlement");
        started.session.detach_finalize().await;
        assert_cleanup_completed(&admissions, &budget, &started.request_id);
    });
}

#[test]
fn settlement_failure_keeps_provider_error_and_releases_concurrency_once() {
    block_on(async {
        for fail_settlement in [false, true] {
            let admissions = Arc::new(Admissions::default());
            let budget = Arc::new(Budget {
                active: admissions.active.clone(),
                fail_settlement,
                ..Default::default()
            });
            let diagnostics = Arc::new(crate::RecordingDiagnostics::default());
            let service = charged_service_with_diagnostics(
                admissions.clone(),
                Some(budget.clone()),
                true,
                diagnostics.clone(),
            );
            let mut started = service
                .start(request(&service, ClientTransport::WebSocket))
                .await
                .unwrap();
            consume_charged_prefix(started.session.as_mut()).await;
            assert!(matches!(
                started.session.next_event().await,
                Err(EngineError::Provider(error)) if error.kind() == ProviderErrorKind::InvalidRequest
            ));
            assert!(started.session.is_finalized());
            started.session.detach_finalize().await;
            // Store 端口已接管精确费用后，结算错误不能改写 Provider 错误或触发第二次结算
            assert_cleanup_completed(&admissions, &budget, &started.request_id);
            let failures = diagnostics.0.lock().unwrap();
            assert_eq!(failures.len(), usize::from(fail_settlement));
            if let Some(failure) = failures.first() {
                assert_eq!(failure.operation, "settle_client_budget");
                assert_eq!(
                    failure.correlation_id.as_deref(),
                    Some(started.request_id.as_str())
                );
                assert!(
                    failure
                        .details
                        .as_ref()
                        .unwrap()
                        .as_str()
                        .contains("PRIVATE_SETTLEMENT_CAUSE")
                );
                assert!(!format!("{failure:?}").contains("PRIVATE_SETTLEMENT_CAUSE"));
            }
        }
    });
}

use async_trait::async_trait;
use bytes::Bytes;
use futures::{channel::oneshot, executor::block_on, future::BoxFuture};
use gateway_core::account::{
    AccountCandidate, AccountEligibilityPolicy, AccountModelAccess, AccountModelAccessMode,
    AccountRuntimeSignals, AccountSelectionContext, AccountWeight, CredentialRevision,
    CredentialState, FastMode, ProviderAccount, ProviderAccountId, QuotaState,
};
use gateway_core::engine::admission::{
    ClientAdmissionDecision, ClientAdmissionError, ClientAdmissionPort, ClientAdmissionRecovery,
    ClientAdmissionRequest, ClientAdmissionRestoreResult,
};
use gateway_core::engine::authentication::{
    ClientAuthenticationRequest, FrontendAuthenticationDecision, FrontendAuthenticationError,
    FrontendAuthenticationExtensionIndex, FrontendAuthenticationPlan,
};
use gateway_core::engine::continuation::{
    NativeContinuationPin, NativeContinuationPort, NativeContinuationStoreError, PreviousResponseId,
};
use gateway_core::engine::execution::{
    ClientApiKeyUsageSink, ClientKeyVerifier, ClientTransport, DefaultExecutionService,
    ExecutionRequestMetadata, ExecutionService, ExecutionSession, StartExecution,
    StartProviderExecution,
};
use gateway_core::engine::nested::NestedModelExecutionRequest;
use gateway_core::engine::observation::{
    RequestObservation, RequestObservationOutcome, RequestObserverExtensionIndex,
    RequestObserverPlan, WebSocketResponseObservation,
};
use gateway_core::engine::policy::{
    AccountPolicyError, AccountScheduleDecision, AccountScheduleInput, ModelRouteDecision,
    ModelRouteInput, RequestPolicyExtensionIndex, RequestPolicyFault, RequestPolicyPlan,
    RequestPolicyScope, RequestPolicyStage, RetryDecision,
};
use gateway_core::engine::probe::{AccountProbe, AccountProbeErrorSource, AccountProbeRequest};
use gateway_core::engine::provider::{
    NativeResponseTranslator, Provider, ProviderCallMetadata, ProviderRegistry, ProviderRequest,
    ProviderRequestObservation, ProviderStream,
};
use gateway_core::engine::{
    AttemptContext, AttemptRecord, CommitRequirement, EngineError, ExecutionOutcome,
    ExecutionStore, IntermediateFailure, ModelRequestFinalization, ModelRequestId, NewModelRequest,
    ProbeFailure, RecoveryReport,
};
use gateway_core::error::{
    ClientVisibleUpstreamResponse, GatewayErrorKind, ProviderError, ProviderErrorKind, StoreError,
    StoreErrorKind,
};
use gateway_core::event::{GatewayEvent, ProtocolWireEvent, ProviderEvent, ResponseMeta};
use gateway_core::metering::{
    CostEstimateStatus, CostSource, Decimal, ProviderReportedCost, Usage,
};
use gateway_core::operation::{
    GenerateRequest, ImageRequest, ImageRequestKind, Operation, OperationKind, ProtocolPayload,
    ProviderHttpMethod, ProviderHttpRequest, RawHttpPayload, RawJsonPayload, TokenCountRequest,
};
use gateway_core::policy::{ClientApiKeyId, ClientPolicy, PlaintextClientApiKey, RateLimits};
use gateway_core::routing::{
    AccountGroupId, ClientRoutingScope, ConfigRevision, FrozenAccountScope, ModelCapabilities,
    ProviderCatalogGeneration, ProviderKind, ProviderModel, ProviderModelCapabilities,
    PublicModelId, RoutingGroupSnapshot, RuntimeAccount, RuntimeAccountDirectory, RuntimeSnapshot,
    UpstreamModelId,
};
use gateway_core::runtime::RuntimeSnapshotHandle;
use gateway_core::upstream::{UpstreamSendState, UpstreamTransport};
use serde_json::{Value, json};

#[test]
fn account_probe_should_not_write_to_the_persistent_execution_store() {
    let store = Arc::new(TrackingExecutionStore::default());
    let service = DefaultExecutionService::new(
        RuntimeSnapshotHandle::new(probe_snapshot()),
        store.clone(),
        ProviderRegistry::default(),
        Arc::new(UnusedAdmissions),
        Arc::new(UnusedContinuation),
        Arc::new(RecordingClientApiKeyUsage::default()),
        Arc::new(crate::RecordingDiagnostics::default()),
    );

    let error = block_on(service.probe(
        AccountProbeRequest {
            target: AccountProbeTarget::ConnectionTest(
                ProviderAccountId::new("acct_probe").expect("account ID"),
            ),
            provider_kind: ProviderKind::new("openai").expect("provider kind"),
            upstream_model: UpstreamModelId::new("gpt-probe").expect("model ID"),
            operation: probe_operation(),
        },
        None,
    ))
    .expect_err("empty Provider registry should stop the probe after it starts");

    assert_eq!(error.kind(), GatewayErrorKind::NoAvailableProvider);
    assert_eq!(error.source(), AccountProbeErrorSource::Gateway);
    assert_eq!(error.send_state(), None);
    assert!(!store.touched.load(Ordering::SeqCst));
}

#[test]
fn probe_failures_should_be_observable_without_a_model_request_row() {
    let store = Arc::new(TrackingExecutionStore::default());
    let providers = ProviderRegistry::new([
        Arc::new(FailingProvider { include_body: true }) as Arc<dyn Provider>
    ])
    .expect("provider registry");
    let service = DefaultExecutionService::new(
        RuntimeSnapshotHandle::new(probe_snapshot()),
        store.clone(),
        providers,
        Arc::new(UnusedAdmissions),
        Arc::new(UnusedContinuation),
        Arc::new(RecordingClientApiKeyUsage::default()),
        Arc::new(crate::RecordingDiagnostics::default()),
    );

    let error = block_on(service.probe(
        AccountProbeRequest {
            target: AccountProbeTarget::ConnectionTest(
                ProviderAccountId::new("acct_probe").expect("account ID"),
            ),
            provider_kind: ProviderKind::new("openai").expect("provider kind"),
            upstream_model: UpstreamModelId::new("gpt-probe").expect("model ID"),
            operation: probe_operation(),
        },
        None,
    ))
    .expect_err("the provider rejects every probe");

    assert_eq!(error.kind(), GatewayErrorKind::UpstreamUnavailable);
    assert_eq!(error.source(), AccountProbeErrorSource::Upstream);
    assert_eq!(error.send_state(), Some(UpstreamSendState::NotSent));
    let upstream = error
        .upstream_response()
        .expect("probe must preserve its request-local upstream response");
    assert_eq!(upstream.status(), 502);
    assert_eq!(
        upstream.content_type(),
        Some(b"application/json".as_slice())
    );
    assert_eq!(
        upstream.body(),
        Some(&Bytes::from_static(
            br#"{"error":{"message":"source upstream failure"}}"#
        )),
    );
    assert!(!format!("{error:?}").contains("source upstream failure"));
    assert!(!store.touched.load(Ordering::SeqCst));
    assert_eq!(store.probe_failures(), vec!["transport".to_owned()]);
}

#[test]
fn provider_local_probe_failure_should_remain_distinct_from_upstream() {
    let store = Arc::new(TrackingExecutionStore::default());
    let providers = ProviderRegistry::new([Arc::new(LocalFailingProvider) as Arc<dyn Provider>])
        .expect("provider registry");
    let service = DefaultExecutionService::new(
        RuntimeSnapshotHandle::new(probe_snapshot()),
        store,
        providers,
        Arc::new(UnusedAdmissions),
        Arc::new(UnusedContinuation),
        Arc::new(RecordingClientApiKeyUsage::default()),
        Arc::new(crate::RecordingDiagnostics::default()),
    );

    let error = block_on(service.probe(
        AccountProbeRequest {
            target: AccountProbeTarget::ConnectionTest(
                ProviderAccountId::new("acct_probe").expect("account ID"),
            ),
            provider_kind: ProviderKind::new("openai").expect("provider kind"),
            upstream_model: UpstreamModelId::new("gpt-probe").expect("model ID"),
            operation: probe_operation(),
        },
        None,
    ))
    .expect_err("the Provider rejects the probe before sending it");

    assert_eq!(error.source(), AccountProbeErrorSource::Provider);
    assert_eq!(error.send_state(), Some(UpstreamSendState::NotSent));
    assert!(error.upstream_response().is_none());
    assert_eq!(
        error.proxy_hint(),
        Some(gateway_core::error::ProxyConnectionHint::InvalidConfiguration)
    );
}

#[test]
fn diagnostic_probe_uses_global_profile_without_data_plane_account_model_policy() {
    let provider = ProviderKind::new("openai").expect("provider");
    let account_id = ProviderAccountId::new("acct_probe").expect("account");
    let snapshot = probe_snapshot().with_account_directory(Arc::new(RuntimeAccountDirectory::new(
        BTreeMap::from([(
            account_id.clone(),
            RuntimeAccount::new(provider.clone(), BTreeSet::new()).with_model_access(
                AccountModelAccess::new(
                    AccountModelAccessMode::Denylist,
                    vec!["gpt-probe".to_owned()],
                )
                .expect("model policy"),
            ),
        )]),
    )));
    let profile = gateway_core::account::OpaqueProviderData::new(
        json!({"identity":"global-probe"})
            .as_object()
            .unwrap()
            .clone(),
    );
    let settings = snapshot
        .settings()
        .clone()
        .with_request_profiles(BTreeMap::from([(provider.clone(), profile.clone())]));
    let snapshot = snapshot.with_settings(&settings).unwrap();
    let service = DefaultExecutionService::new(
        RuntimeSnapshotHandle::new(snapshot),
        Arc::new(TrackingExecutionStore::default()),
        ProviderRegistry::new([Arc::new(ProfileCheckingProvider(profile)) as Arc<dyn Provider>])
            .expect("providers"),
        Arc::new(UnusedAdmissions),
        Arc::new(UnusedContinuation),
        Arc::new(RecordingClientApiKeyUsage::default()),
        Arc::new(crate::RecordingDiagnostics::default()),
    );

    let error = block_on(service.probe(
        AccountProbeRequest {
            target: AccountProbeTarget::ConnectionTest(account_id),
            provider_kind: provider,
            upstream_model: UpstreamModelId::new("gpt-probe").expect("model"),
            operation: probe_operation(),
        },
        None,
    ))
    .expect_err("the diagnostic reaches the selected Provider");

    assert_eq!(error.source(), AccountProbeErrorSource::Provider);
}

#[test]
fn fixed_account_probe_reaches_the_provider_for_a_model_absent_from_its_public_catalog() {
    use gateway_core::error::RoutingError;

    let provider = ProviderKind::new("openai").unwrap();
    let account = ProviderAccountId::new("acct_probe").unwrap();
    let model = "unlisted-probe-model";
    let snapshot = probe_snapshot();
    let ordinary = snapshot.plan(
        &PublicModelId::new(model).unwrap(),
        &probe_operation(),
        account_scope(&provider, account.as_str()),
        &Default::default(),
    );
    assert!(matches!(ordinary, Err(RoutingError::ModelNotFound { .. })));

    let service = DefaultExecutionService::new(
        RuntimeSnapshotHandle::new(snapshot),
        Arc::new(TrackingExecutionStore::default()),
        ProviderRegistry::new([Arc::new(LocalFailingProvider) as Arc<dyn Provider>]).unwrap(),
        Arc::new(UnusedAdmissions),
        Arc::new(UnusedContinuation),
        Arc::new(RecordingClientApiKeyUsage::default()),
        Arc::new(crate::RecordingDiagnostics::default()),
    );
    let error = block_on(service.probe(
        AccountProbeRequest {
            target: AccountProbeTarget::ConnectionTest(account),
            provider_kind: provider,
            upstream_model: UpstreamModelId::new(model).unwrap(),
            operation: probe_operation(),
        },
        None,
    ))
    .expect_err("the fixed provider reports its own connection failure");
    assert_eq!(error.source(), AccountProbeErrorSource::Provider);
}

#[test]
fn probe_observation_store_failure_preserves_the_provider_error() {
    let store = Arc::new(TrackingExecutionStore {
        fail_probe_observation: AtomicBool::new(true),
        ..TrackingExecutionStore::default()
    });
    let providers = ProviderRegistry::new([Arc::new(FailingProvider {
        include_body: false,
    }) as Arc<dyn Provider>])
    .expect("provider registry");
    let service = DefaultExecutionService::new(
        RuntimeSnapshotHandle::new(probe_snapshot()),
        store.clone(),
        providers,
        Arc::new(UnusedAdmissions),
        Arc::new(UnusedContinuation),
        Arc::new(RecordingClientApiKeyUsage::default()),
        Arc::new(crate::RecordingDiagnostics::default()),
    );

    let error = block_on(service.probe(
        AccountProbeRequest {
            target: AccountProbeTarget::ConnectionTest(
                ProviderAccountId::new("acct_probe").expect("account ID"),
            ),
            provider_kind: ProviderKind::new("openai").expect("provider kind"),
            upstream_model: UpstreamModelId::new("gpt-probe").expect("model ID"),
            operation: probe_operation(),
        },
        None,
    ))
    .expect_err("the provider error must survive observation failure");

    assert_eq!(error.kind(), GatewayErrorKind::UpstreamUnavailable);
    assert!(!store.touched.load(Ordering::SeqCst));
    assert!(store.probe_failures().is_empty());
    let upstream = error.upstream_response().unwrap();
    assert_eq!(upstream.status(), 403);
    assert!(upstream.body().is_none());
    assert!(upstream.content_type().is_none());
}

struct FailingProvider {
    include_body: bool,
}

#[derive(Clone, Copy)]
enum CatalogProvider {
    Native,
    Empty,
    Unavailable,
    Generic,
    Xai,
}

#[async_trait]
impl Provider for CatalogProvider {
    fn name(&self) -> &'static str {
        match self {
            Self::Xai => "xai",
            _ => "openai",
        }
    }
    fn catalog_generation(&self) -> ProviderCatalogGeneration {
        ProviderCatalogGeneration::default()
    }
    async fn query_model_capabilities(
        &self,
    ) -> Result<Vec<ProviderModelCapabilities>, ProviderError> {
        Ok(Vec::new())
    }
    async fn query_client_model_catalog(
        &self,
        _client_api_key_id: &ClientApiKeyId,
        scope: &FrozenAccountScope,
        protocol: &str,
        version: &str,
        _peer_route: Option<&http::HeaderValue>,
        _has_upstream_adapters: bool,
    ) -> Result<
        Option<Vec<gateway_core::routing::ProviderModelDescriptor>>,
        gateway_core::routing::ProviderCatalogUnavailable,
    > {
        assert!(scope.allows(&ProviderAccountId::new("acct_start").expect("account")));
        assert!(!scope.allows(&ProviderAccountId::new("acct_other").expect("account")));
        assert_eq!((protocol, version), ("openai", "0.154.0"));
        match self {
            Self::Unavailable => return Err(gateway_core::routing::ProviderCatalogUnavailable),
            Self::Empty => return Ok(Some(Vec::new())),
            Self::Xai => return Ok(None),
            Self::Native | Self::Generic => {}
        }
        let mut models = ["gpt-new", "gpt-start"]
            .into_iter()
            .map(|id| gateway_core::routing::ProviderModelDescriptor {
                feature_sources: BTreeMap::from([
                    (
                        Feature::Daybreak(Daybreak::Blue),
                        vec![ProviderAccountId::new("acct_start").unwrap()],
                    ),
                    (
                        Feature::Daybreak(Daybreak::Red),
                        vec![ProviderAccountId::new("acct_start").unwrap()],
                    ),
                ]),
                model: UpstreamModelId::new(id).expect("id"),
                content: gateway_core::routing::ProviderModelContent::Native(
                    RawJsonPayload::new(
                        "codex",
                        serde_json::to_vec(&json!({"slug":id,"future":null}))
                            .expect("JSON")
                            .into(),
                    )
                    .expect("payload"),
                ),
            })
            .collect::<Vec<_>>();
        if matches!(self, Self::Generic) {
            models.extend(["shared-model", "z-last"].map(|id| {
                gateway_core::routing::ProviderModelDescriptor {
                    feature_sources: BTreeMap::new(),
                    model: UpstreamModelId::new(id).unwrap(),
                    content: gateway_core::routing::ProviderModelContent::Adapted(
                        gateway_core::routing::ModelPresentation::new(
                            Some(format!("Provider {id}")),
                            None,
                        ),
                    ),
                }
            }));
        }
        Ok(Some(models))
    }
    async fn execute(
        self: Arc<Self>,
        _: ProviderRequest,
        _: AttemptContext,
    ) -> Result<ProviderStream, ProviderError> {
        panic!("catalog must not use metered execution")
    }
}

struct CatalogContributions {
    aliases: Vec<ContributedModelAlias>,
    models: Vec<ContributedModel>,
}

impl ExtensionSetLease for CatalogContributions {
    fn is_ready(&self) -> bool {
        true
    }
    fn model_aliases(&self) -> &[ContributedModelAlias] {
        &self.aliases
    }
    fn models(&self) -> &[ContributedModel] {
        &self.models
    }
}

#[derive(Debug)]
struct AliasAdapter;

impl gateway_core::engine::upstream_adapter::UpstreamAdapter for AliasAdapter {
    fn execute(
        self: Arc<Self>,
        _: gateway_core::engine::upstream_adapter::UpstreamAdapterInvocation,
    ) -> gateway_core::engine::provider::EventStream {
        panic!("catalog lookup cannot execute an adapter")
    }
    fn transport(&self) -> &str {
        "http_sse"
    }
    fn supports_authentication(&self, _: &str) -> bool {
        true
    }
}

impl UpstreamAdapterPlan for AliasAdapter {
    fn select(
        &self,
        route: gateway_core::engine::ModelRouteScope<'_>,
        _: &ProviderKind,
        account: Option<&ProviderAccountId>,
    ) -> Result<UpstreamAdapterSelection, ProviderError> {
        assert_eq!(route.client_api_key.as_str(), "key_start_test");
        assert_eq!(account.unwrap().as_str(), "acct_start");
        if route.model == "alias" {
            return Ok(UpstreamAdapterSelection::Adapter(Arc::new(Self)));
        }
        Ok(UpstreamAdapterSelection::Native)
    }
}

#[test]
fn client_catalog_limits_live_features_to_published_routes_and_native_accounts_by_alias() {
    let original = start_snapshot();
    let provider = ProviderKind::new("openai").unwrap();
    let extensions = ExecutionExtensionIndex::default();
    let id = ExtensionSetId::new("catalog-adapter".into()).unwrap();
    let _plans = extensions
        .register(
            id.clone(),
            Arc::new(ExecutionExtensionPlans {
                upstream_adapters: Some(Arc::new(AliasAdapter)),
                ..Default::default()
            }),
        )
        .unwrap();
    let blue = Feature::Daybreak(Daybreak::Blue);
    let red = Feature::Daybreak(Daybreak::Red);
    for published in [vec![red], vec![blue, red]] {
        let mut capabilities = ModelCapabilities::new([OperationKind::Generate].into(), None)
            .with_upstream_feature_validation();
        for &feature in &published {
            capabilities =
                capabilities.with_feature(feature, gateway_core::routing::SupportLevel::Native);
        }
        let snapshot = RuntimeSnapshot::new(
            ConfigRevision::new(1).unwrap(),
            original
                .settings()
                .clone()
                .with_model_mappings(BTreeMap::from([(
                    "alias".to_owned(),
                    "gpt-start".to_owned(),
                )])),
            vec![provider.clone()],
            vec![ProviderModel::new(
                provider.clone(),
                UpstreamModelId::new("gpt-start").unwrap(),
                capabilities,
            )],
            original.client_policies().cloned().collect(),
        )
        .unwrap()
        .with_extensions(Some(ExtensionSetReference::new(
            id.clone(),
            Arc::new(CatalogContributions {
                aliases: vec![],
                models: vec![],
            }),
        )));
        let service = DefaultExecutionService::new(
            RuntimeSnapshotHandle::new(snapshot),
            Arc::new(TrackingExecutionStore::default()),
            ProviderRegistry::new([Arc::new(CatalogProvider::Native) as Arc<dyn Provider>])
                .unwrap(),
            Arc::new(UnusedAdmissions),
            Arc::new(UnusedContinuation),
            Arc::new(RecordingClientApiKeyUsage::default()),
            Arc::new(crate::RecordingDiagnostics::default()),
        )
        .with_execution_extensions(extensions.clone());
        let client = service.authenticate("sk_start_test").unwrap();
        let entries = block_on(service.client_model_catalog(
            &client,
            ModelCatalogFilter::Generation("openai"),
            "0.154.0",
            None,
        ))
        .unwrap();
        assert_eq!(entries.len(), 2);
        for entry in entries {
            let gateway_core::routing::PublicModelDescriptor::Native {
                model, features, ..
            } = entry
            else {
                panic!("native")
            };
            match model.as_str() {
                "alias" => assert!(features.is_empty()),
                "gpt-start" => assert_eq!(features, published.iter().copied().collect()),
                _ => panic!("unknown model"),
            }
        }
    }
}

#[test]
fn client_catalog_forwards_scope_maps_whole_objects_and_omits_unroutable_models() {
    for provider in [
        CatalogProvider::Native,
        CatalogProvider::Empty,
        CatalogProvider::Unavailable,
    ] {
        let contributed = [
            ("gpt-start", "acct_start"),
            ("adapted", "acct_start"),
            ("private-model", "acct_other"),
        ]
        .into_iter()
        .map(|(id, account)| ContributedModel {
            owner: "catalog-plugin".into(),
            protocol: "openai".into(),
            id: PublicModelId::new(id).unwrap(),
            provider: ProviderKind::new("openai").unwrap(),
            accounts: Arc::new([ProviderAccountId::new(account).unwrap()].into()),
            capabilities: ModelCapabilities::new([OperationKind::Generate].into(), None),
            presentation: gateway_core::routing::ModelPresentation::new(
                Some(format!("Plugin {id}")),
                None,
            ),
        })
        .collect();
        let snapshot = start_snapshot();
        let settings = snapshot
            .settings()
            .clone()
            .with_model_mappings(BTreeMap::from([
                ("alias".to_owned(), "gpt-start".to_owned()),
                ("missing-alias".to_owned(), "unavailable-model".to_owned()),
            ]));
        let snapshot = snapshot
            .with_settings(&settings)
            .unwrap()
            .with_extensions(Some(ExtensionSetReference::new(
                ExtensionSetId::new("catalog-aliases".into()).unwrap(),
                Arc::new(CatalogContributions {
                    aliases: vec![ContributedModelAlias {
                        owner: "catalog-plugin".into(),
                        id: PublicModelId::new("plugin-alias").unwrap(),
                        provider: ProviderKind::new("openai").unwrap(),
                        target: UpstreamModelId::new("gpt-start").unwrap(),
                    }],
                    models: contributed,
                }),
            )));
        let service = DefaultExecutionService::new(
            RuntimeSnapshotHandle::new(snapshot),
            Arc::new(TrackingExecutionStore::default()),
            ProviderRegistry::new([Arc::new(provider) as Arc<dyn Provider>]).expect("registry"),
            Arc::new(UnusedAdmissions),
            Arc::new(UnusedContinuation),
            Arc::new(RecordingClientApiKeyUsage::default()),
            Arc::new(crate::RecordingDiagnostics::default()),
        );
        let client = service.authenticate("sk_start_test").expect("authenticate");
        let result = block_on(service.client_model_catalog(
            &client,
            ModelCatalogFilter::Generation("openai"),
            "0.154.0",
            None,
        ));
        if matches!(provider, CatalogProvider::Unavailable) {
            assert!(
                result.is_err(),
                "native failure cannot use the global synthesized catalog"
            );
            continue;
        }
        let models = result.expect("models");
        let adapted = models
            .iter()
            .filter_map(|entry| match entry {
                gateway_core::routing::PublicModelDescriptor::Adapted(profile) => {
                    Some(profile.model().as_str())
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            adapted,
            if matches!(provider, CatalogProvider::Empty) {
                vec!["gpt-start", "adapted"]
            } else {
                vec!["adapted"]
            }
        );
        if matches!(provider, CatalogProvider::Empty) {
            assert_eq!(models.len(), 2);
            continue;
        }
        let pairs = models
            .iter()
            .filter(|entry| {
                matches!(
                    entry,
                    gateway_core::routing::PublicModelDescriptor::Native { .. }
                )
            })
            .map(|entry| {
                let gateway_core::routing::PublicModelDescriptor::Native { model, payload, .. } =
                    entry
                else {
                    panic!("native required")
                };
                (model.as_str(), payload.body())
            })
            .collect::<Vec<_>>();
        assert_eq!(
            pairs.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            ["gpt-start", "alias", "plugin-alias"]
        );
        assert_eq!(pairs[0].1, pairs[1].1, "Core preserves alias payload bytes");
        assert_eq!(
            pairs[0].1, pairs[2].1,
            "插件别名使用相同原生对象，不伪造字段"
        );
    }
}

#[test]
fn client_catalog_prefers_scoped_profiles_in_provider_order() {
    use gateway_core::routing::{ModelPresentation, PublicModelDescriptor};

    for provider in [CatalogProvider::Generic, CatalogProvider::Xai] {
        let kind = ProviderKind::new(provider.name()).unwrap();
        let capabilities = ModelCapabilities::new([OperationKind::Generate].into(), None);
        let presentation =
            |source: &str, id: &str| ModelPresentation::new(Some(format!("{source} {id}")), None);
        let provider_models = ["shared-model", "z-last"].map(|id| {
            ProviderModel::new(
                kind.clone(),
                UpstreamModelId::new(id).unwrap(),
                capabilities.clone(),
            )
            .with_presentation(presentation("Provider", id))
        });
        let contributions = [
            ("extra", "acct_start"),
            ("messages-only", "acct_start"),
            ("z-last", "acct_other"),
            ("shared-model", "acct_start"),
        ]
        .map(|(id, account)| ContributedModel {
            owner: "catalog-plugin".into(),
            protocol: if id == "messages-only" {
                "anthropic"
            } else {
                "openai"
            }
            .into(),
            id: PublicModelId::new(id).unwrap(),
            provider: kind.clone(),
            accounts: Arc::new([ProviderAccountId::new(account).unwrap()].into()),
            capabilities: capabilities.clone(),
            presentation: presentation("Plugin", id).with_agent_tools(true, true),
        });
        let policy = ClientPolicy::new(
            ClientApiKeyId::new("key_start_test").unwrap(),
            PlaintextClientApiKey::new("sk_start_test").unwrap(),
            account_scope(&kind, "acct_start"),
            true,
            RateLimits::unlimited(),
        );
        let snapshot = RuntimeSnapshot::new(
            ConfigRevision::new(1).unwrap(),
            gateway_core::settings::SettingsValues::new(1, "smart", Default::default(), None, None),
            vec![kind],
            provider_models.into(),
            vec![policy],
        )
        .unwrap()
        .with_extensions(Some(ExtensionSetReference::new(
            ExtensionSetId::new("catalog-precedence".into()).unwrap(),
            Arc::new(CatalogContributions {
                aliases: vec![],
                models: contributions.into(),
            }),
        )));
        let service = DefaultExecutionService::new(
            RuntimeSnapshotHandle::new(snapshot),
            Arc::new(TrackingExecutionStore::default()),
            ProviderRegistry::new([Arc::new(provider) as Arc<dyn Provider>]).unwrap(),
            Arc::new(UnusedAdmissions),
            Arc::new(UnusedContinuation),
            Arc::new(RecordingClientApiKeyUsage::default()),
            Arc::new(crate::RecordingDiagnostics::default()),
        );
        let client = service.authenticate("sk_start_test").unwrap();
        let models = block_on(service.client_model_catalog(
            &client,
            ModelCatalogFilter::Generation("openai"),
            "0.154.0",
            None,
        ))
        .unwrap();
        let profiles = models
            .iter()
            .map(|entry| {
                let PublicModelDescriptor::Adapted(profile) = entry else {
                    panic!("expected adapted catalog")
                };
                (
                    profile.model().as_str(),
                    profile.presentation().display_name().unwrap(),
                    profile.presentation().parallel_tool_calls(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            profiles,
            [
                ("shared-model", "Plugin shared-model", true),
                ("z-last", "Provider z-last", false),
                ("extra", "Plugin extra", true),
            ],
            "{}",
            provider.name()
        );
    }
}

#[async_trait]
impl Provider for FailingProvider {
    fn name(&self) -> &'static str {
        "openai"
    }

    fn catalog_generation(&self) -> ProviderCatalogGeneration {
        ProviderCatalogGeneration::default()
    }

    async fn query_model_capabilities(
        &self,
    ) -> Result<Vec<ProviderModelCapabilities>, ProviderError> {
        Ok(Vec::new())
    }

    async fn execute(
        self: Arc<Self>,
        _request: ProviderRequest,
        _context: AttemptContext,
    ) -> Result<ProviderStream, ProviderError> {
        if !self.include_body {
            return Err(ProviderError::new(
                ProviderErrorKind::PermissionDenied,
                UpstreamSendState::Sent,
            )
            .with_status(403));
        }
        Err(
            ProviderError::new(ProviderErrorKind::Transport, UpstreamSendState::NotSent)
                .with_client_visible_upstream_response(ClientVisibleUpstreamResponse::new(
                    502,
                    Some(b"application/json".to_vec()),
                    Bytes::from_static(br#"{"error":{"message":"source upstream failure"}}"#),
                )),
        )
    }
}

struct LocalFailingProvider;

struct ProfileCheckingProvider(gateway_core::account::OpaqueProviderData);

#[async_trait]
impl Provider for ProfileCheckingProvider {
    fn name(&self) -> &'static str {
        "openai"
    }

    fn catalog_generation(&self) -> ProviderCatalogGeneration {
        ProviderCatalogGeneration::default()
    }

    async fn query_model_capabilities(
        &self,
    ) -> Result<Vec<ProviderModelCapabilities>, ProviderError> {
        Ok(Vec::new())
    }

    async fn execute(
        self: Arc<Self>,
        request: ProviderRequest,
        context: AttemptContext,
    ) -> Result<ProviderStream, ProviderError> {
        assert_eq!(context.request_profile(), Some(&self.0));
        Arc::new(LocalFailingProvider)
            .execute(request, context)
            .await
    }
}

#[async_trait]
impl Provider for LocalFailingProvider {
    fn name(&self) -> &'static str {
        "openai"
    }

    fn catalog_generation(&self) -> ProviderCatalogGeneration {
        ProviderCatalogGeneration::default()
    }

    async fn query_model_capabilities(
        &self,
    ) -> Result<Vec<ProviderModelCapabilities>, ProviderError> {
        Ok(Vec::new())
    }

    async fn execute(
        self: Arc<Self>,
        _: ProviderRequest,
        _: AttemptContext,
    ) -> Result<ProviderStream, ProviderError> {
        Err(
            ProviderError::new(ProviderErrorKind::Unsupported, UpstreamSendState::NotSent)
                .with_diagnostic(
                    gateway_core::error::ProviderDiagnostic::new(
                        "Unsupported account proxy configuration",
                    )
                    .with_proxy_hint(
                        gateway_core::error::ProxyConnectionHint::InvalidConfiguration,
                    ),
                ),
        )
    }
}

struct ColdFailingProvider {
    requested_model: Option<PublicModelId>,
}

#[async_trait]
impl Provider for ColdFailingProvider {
    fn name(&self) -> &'static str {
        "openai"
    }

    fn catalog_generation(&self) -> ProviderCatalogGeneration {
        ProviderCatalogGeneration::default()
    }

    fn request_observation(&self, _: &Operation, _: &ClientApiKeyId) -> ProviderRequestObservation {
        ProviderRequestObservation {
            requested_model: self.requested_model.clone(),
            ..Default::default()
        }
    }

    async fn query_model_capabilities(
        &self,
    ) -> Result<Vec<ProviderModelCapabilities>, ProviderError> {
        Ok(Vec::new())
    }

    async fn execute(
        self: Arc<Self>,
        request: ProviderRequest,
        _: AttemptContext,
    ) -> Result<ProviderStream, ProviderError> {
        let metadata = ProviderCallMetadata::for_provider_endpoint(
            request.candidate().provider().clone(),
            ProviderAccountId::new("acct_usage").expect("account"),
            UpstreamTransport::new("http_json").expect("transport"),
        );
        Ok(ProviderStream::new(
            metadata,
            futures::stream::once(async {
                Err(ProviderError::new(
                    ProviderErrorKind::Transport,
                    UpstreamSendState::NotSent,
                ))
            }),
            (),
        ))
    }
}

#[test]
fn successful_authentication_should_record_client_key_usage() {
    let usage = Arc::new(RecordingClientApiKeyUsage::default());
    let service = DefaultExecutionService::new(
        RuntimeSnapshotHandle::new(client_snapshot()),
        Arc::new(TrackingExecutionStore::default()),
        ProviderRegistry::default(),
        Arc::new(UnusedAdmissions),
        Arc::new(UnusedContinuation),
        usage.clone(),
        Arc::new(crate::RecordingDiagnostics::default()),
    );

    service
        .authenticate("sk_usage_test")
        .expect("successful authentication");

    assert_eq!(usage.recorded(), vec!["key_usage_test".to_owned()]);
}

#[test]
fn client_key_verification_should_not_record_client_key_usage() {
    let usage = Arc::new(RecordingClientApiKeyUsage::default());
    let service = DefaultExecutionService::new(
        RuntimeSnapshotHandle::new(client_snapshot()),
        Arc::new(TrackingExecutionStore::default()),
        ProviderRegistry::default(),
        Arc::new(UnusedAdmissions),
        Arc::new(UnusedContinuation),
        usage.clone(),
        Arc::new(crate::RecordingDiagnostics::default()),
    );

    let key_id = service
        .verify_client_key("sk_usage_test")
        .expect("client key verification");

    assert_eq!(key_id.as_str(), "key_usage_test");
    assert!(usage.recorded().is_empty());
}

#[test]
fn request_verification_should_apply_entry_authentication_without_recording_key_usage() {
    block_on(async {
        let usage = Arc::new(RecordingClientApiKeyUsage::default());
        let service = DefaultExecutionService::new(
            RuntimeSnapshotHandle::new(client_snapshot()),
            Arc::new(TrackingExecutionStore::default()),
            ProviderRegistry::default(),
            Arc::new(UnusedAdmissions),
            Arc::new(UnusedContinuation),
            usage.clone(),
            Arc::new(crate::RecordingDiagnostics::default()),
        );

        let client = service
            .verify_request(
                ClientAuthenticationRequest::bearer("sk_usage_test")
                    .expect("client authentication request"),
            )
            .await
            .expect("request verification");

        assert_eq!(client.policy().key_id().as_str(), "key_usage_test");
        assert!(usage.recorded().is_empty());
    });
}

#[test]
fn provider_endpoint_should_persist_its_real_v1_endpoint() {
    assert_provider_endpoint_observation(None);
    assert_provider_endpoint_observation(Some("gpt-image-2"));
}

fn assert_provider_endpoint_observation(model: Option<&str>) {
    let store = Arc::new(TrackingExecutionStore::default());
    let service = DefaultExecutionService::new(
        RuntimeSnapshotHandle::new(client_snapshot()),
        store.clone(),
        ProviderRegistry::new([Arc::new(ColdFailingProvider {
            requested_model: model.map(|model| PublicModelId::new(model).expect("model")),
        }) as Arc<dyn Provider>])
        .expect("provider registry"),
        Arc::new(UnusedAdmissions),
        Arc::new(UnusedContinuation),
        Arc::new(RecordingClientApiKeyUsage::default()),
        Arc::new(crate::RecordingDiagnostics::default()),
    );
    let client = service
        .authenticate("sk_usage_test")
        .expect("authenticated client");
    let operation = Operation::GenerateImage(ImageRequest::from_raw_json(
        ImageRequestKind::Generation,
        RawJsonPayload::new(
            "openai",
            Bytes::from_static(br#"{"model":"gpt-image-2","prompt":"hello"}"#),
        )
        .expect("image payload"),
    ));

    let mut started = block_on(service.start_provider_endpoint(StartProviderExecution {
        client,
        provider: ProviderKind::new("openai").expect("provider"),
        upstream_model: None,
        operation,
        metadata: ExecutionRequestMetadata {
            protocol: "openai".to_owned(),
            endpoint: "/v1/images/generations".to_owned(),
            transport: ClientTransport::HttpJson,
            stream: false,
            client_ip: None,
            user_agent: None,
            previous_response_id: None,
        },
    }))
    .expect("provider endpoint request should start without a text catalog entry");

    let error = block_on(started.session.collect_uncommitted())
        .expect_err("the cold provider stops execution after persistence");
    assert_eq!(
        store.model_request_endpoints(),
        vec!["/v1/images/generations".to_owned()],
        "execution error: {error:?}"
    );
    assert_eq!(store.requested_models(), vec![model.map(str::to_owned)]);
    let upstream_models = store.upstream_models();
    assert!(!upstream_models.is_empty());
    assert!(upstream_models.iter().all(Option::is_none));
}

#[test]
fn known_catalog_should_reject_a_model_that_the_provider_did_not_publish() {
    let store = Arc::new(TrackingExecutionStore::default());
    let service = DefaultExecutionService::new(
        RuntimeSnapshotHandle::new(start_snapshot()),
        store.clone(),
        ProviderRegistry::default(),
        Arc::new(UnusedAdmissions),
        Arc::new(UnusedContinuation),
        Arc::new(RecordingClientApiKeyUsage::default()),
        Arc::new(crate::RecordingDiagnostics::default()),
    );
    let client = service
        .authenticate("sk_start_test")
        .expect("authenticated client");
    let model = "gpt-future-not-in-catalog";

    let result = block_on(service.start(StartExecution {
        client,
        public_model: PublicModelId::from_client_wire(model).expect("client model"),
        operation: start_operation_for_model(model),
        metadata: ExecutionRequestMetadata {
            protocol: "openai".to_owned(),
            endpoint: "/v1/responses".to_owned(),
            transport: ClientTransport::HttpJson,
            stream: false,
            client_ip: None,
            user_agent: None,
            previous_response_id: None,
        },
    }));
    let Err(error) = result else {
        panic!("a known provider catalog must be authoritative for model availability");
    };

    assert_eq!(
        (error.kind(), error.client_message()),
        (
            GatewayErrorKind::ModelNotFound,
            "Model unavailable for this API key. Check the model name.",
        )
    );
    let rejections = store.entry_rejections.lock().unwrap();
    assert_eq!(rejections.len(), 1);
    assert!(
        matches!(&rejections[0], gateway_core::engine::EntryRejection::Operational { error, .. } if error.kind() == GatewayErrorKind::ModelNotFound)
    );
    assert!(store.requests.lock().unwrap().is_empty());
}

#[test]
fn continuation_owned_by_another_client_api_key_should_fail_closed() {
    let service = DefaultExecutionService::new(
        RuntimeSnapshotHandle::new(start_snapshot()),
        Arc::new(TrackingExecutionStore::default()),
        ProviderRegistry::default(),
        Arc::new(UnusedAdmissions),
        Arc::new(RejectedContinuation::OwnershipMismatch),
        Arc::new(RecordingClientApiKeyUsage::default()),
        Arc::new(crate::RecordingDiagnostics::default()),
    );
    let client = service
        .authenticate("sk_start_test")
        .expect("authenticated client");

    let result = block_on(service.start(StartExecution {
        client,
        public_model: PublicModelId::new("gpt-start").expect("public model"),
        operation: start_operation(),
        metadata: execution_metadata_with_continuation(),
    }));
    let Err(error) = result else {
        panic!("cross-client continuation must be rejected");
    };

    assert_eq!(error.kind(), GatewayErrorKind::PolicyDenied);
}

#[test]
fn invalid_continuation_record_should_not_be_forwarded_as_an_external_handle() {
    let service = DefaultExecutionService::new(
        RuntimeSnapshotHandle::new(start_snapshot()),
        Arc::new(TrackingExecutionStore::default()),
        ProviderRegistry::default(),
        Arc::new(UnusedAdmissions),
        Arc::new(RejectedContinuation::InvalidData),
        Arc::new(RecordingClientApiKeyUsage::default()),
        Arc::new(crate::RecordingDiagnostics::default()),
    );
    let client = service
        .authenticate("sk_start_test")
        .expect("authenticated client");

    let result = block_on(service.start(StartExecution {
        client,
        public_model: PublicModelId::new("gpt-start").expect("public model"),
        operation: start_operation(),
        metadata: execution_metadata_with_continuation(),
    }));
    let Err(error) = result else {
        panic!("invalid continuation state must be rejected");
    };

    assert_eq!(error.kind(), GatewayErrorKind::Internal);
}

fn execution_metadata_with_continuation() -> ExecutionRequestMetadata {
    ExecutionRequestMetadata {
        protocol: "openai".to_owned(),
        endpoint: "/v1/responses".to_owned(),
        transport: ClientTransport::HttpJson,
        stream: false,
        client_ip: None,
        user_agent: None,
        previous_response_id: Some(PreviousResponseId::new("response-private")),
    }
}

#[derive(Default)]
struct RecordingClientApiKeyUsage {
    ids: Mutex<Vec<String>>,
}

impl RecordingClientApiKeyUsage {
    fn recorded(&self) -> Vec<String> {
        self.ids.lock().expect("recorded API Key IDs").clone()
    }
}

impl ClientApiKeyUsageSink for RecordingClientApiKeyUsage {
    fn record_used(&self, key_id: &ClientApiKeyId) {
        self.ids
            .lock()
            .expect("recorded API Key IDs")
            .push(key_id.as_str().to_owned());
    }
}

#[derive(Default)]
struct TrackingExecutionStore {
    touched: AtomicBool,
    probe_failures: Mutex<Vec<String>>,
    entry_rejections: Mutex<Vec<gateway_core::engine::EntryRejection>>,
    requests: Mutex<Vec<NewModelRequest>>,
    attempts: Mutex<Vec<AttemptRecord>>,
    finalizations: Mutex<Vec<ModelRequestFinalization>>,
    create_gate: Mutex<Option<oneshot::Receiver<()>>>,
    finalize_gate: Mutex<Option<oneshot::Receiver<()>>>,
    creates: AtomicUsize,
    finalizes: AtomicUsize,
    fail_probe_observation: AtomicBool,
}

impl TrackingExecutionStore {
    fn touch(&self) {
        self.touched.store(true, Ordering::SeqCst);
    }

    fn probe_failures(&self) -> Vec<String> {
        self.probe_failures
            .lock()
            .expect("probe failures lock")
            .clone()
    }

    fn model_request_endpoints(&self) -> Vec<String> {
        self.requests
            .lock()
            .expect("model requests lock")
            .iter()
            .map(|request| request.endpoint.clone())
            .collect()
    }

    fn requested_models(&self) -> Vec<Option<String>> {
        self.requests
            .lock()
            .expect("model requests lock")
            .iter()
            .map(|request| {
                request
                    .requested_model
                    .as_ref()
                    .map(|model| model.as_str().to_owned())
            })
            .collect()
    }

    fn upstream_models(&self) -> Vec<Option<String>> {
        self.attempts
            .lock()
            .expect("attempts lock")
            .iter()
            .map(|attempt| {
                attempt
                    .upstream_model_id
                    .as_ref()
                    .map(|model| model.as_str().to_owned())
            })
            .collect()
    }
}

#[async_trait]
impl ExecutionStore for TrackingExecutionStore {
    async fn record_entry_rejection(
        &self,
        rejection: gateway_core::engine::EntryRejection,
    ) -> Result<(), StoreError> {
        self.entry_rejections.lock().unwrap().push(rejection);
        Ok(())
    }

    async fn create_model_request(&self, request: NewModelRequest) -> Result<(), StoreError> {
        self.touch();
        self.creates.fetch_add(1, Ordering::SeqCst);
        let gate = self.create_gate.lock().unwrap().take();
        if let Some(gate) = gate {
            gate.await.expect("create model request gate");
        }
        self.requests
            .lock()
            .expect("model requests lock")
            .push(request);
        Ok(())
    }

    async fn record_attempt(&self, attempt: AttemptRecord) -> Result<(), StoreError> {
        self.touch();
        self.attempts.lock().expect("attempts lock").push(attempt);
        Ok(())
    }

    async fn mark_send_state(
        &self,
        _: &ModelRequestId,
        _: UpstreamSendState,
    ) -> Result<(), StoreError> {
        self.touch();
        Ok(())
    }

    async fn mark_downstream_committed(
        &self,
        _: &ModelRequestId,
        _: SystemTime,
        _: Option<u16>,
    ) -> Result<(), StoreError> {
        self.touch();
        Ok(())
    }

    async fn record_client_status(&self, _: &ModelRequestId, _: u16) -> Result<(), StoreError> {
        self.touch();
        Ok(())
    }

    async fn record_intermediate_failure(&self, _: IntermediateFailure) -> Result<(), StoreError> {
        self.touch();
        Ok(())
    }

    async fn record_probe_failure(&self, failure: ProbeFailure) -> Result<(), StoreError> {
        if self.fail_probe_observation.load(Ordering::SeqCst) {
            return Err(StoreError::new(StoreErrorKind::Unavailable));
        }
        self.probe_failures
            .lock()
            .expect("probe failures lock")
            .push(failure.error.kind().as_str().to_owned());
        Ok(())
    }

    async fn finalize_model_request(
        &self,
        finalization: ModelRequestFinalization,
    ) -> Result<(), StoreError> {
        self.touch();
        self.finalizes.fetch_add(1, Ordering::SeqCst);
        let gate = self.finalize_gate.lock().unwrap().take();
        if let Some(gate) = gate {
            gate.await.expect("finalize model request gate");
        }
        self.finalizations
            .lock()
            .expect("finalizations lock")
            .push(finalization);
        Ok(())
    }

    async fn recover_expired(&self, _: SystemTime) -> Result<RecoveryReport, StoreError> {
        self.touch();
        Ok(RecoveryReport::default())
    }
}

struct UnusedAdmissions;

impl ClientAdmissionPort for UnusedAdmissions {
    fn abandon(
        &self,
        key: &gateway_core::policy::ClientApiKeyId,
        request: &gateway_core::engine::ModelRequestId,
    ) {
        let _ = futures::FutureExt::now_or_never(self.release(key, request));
    }

    fn admit(
        &self,
        _: ClientAdmissionRequest,
    ) -> BoxFuture<'_, Result<ClientAdmissionDecision, ClientAdmissionError>> {
        Box::pin(async { Ok(ClientAdmissionDecision::Granted) })
    }

    fn release<'a>(
        &'a self,
        _: &'a ClientApiKeyId,
        _: &'a ModelRequestId,
    ) -> BoxFuture<'a, Result<bool, ClientAdmissionError>> {
        Box::pin(async { Ok(true) })
    }

    fn restore(
        &self,
        _: ClientAdmissionRecovery,
    ) -> BoxFuture<'_, Result<ClientAdmissionRestoreResult, ClientAdmissionError>> {
        Box::pin(async { Ok(ClientAdmissionRestoreResult::default()) })
    }
}

struct UnusedContinuation;

impl NativeContinuationPort for UnusedContinuation {
    fn resolve<'a>(
        &'a self,
        _: &'a ClientApiKeyId,
        _: &'a PreviousResponseId,
    ) -> BoxFuture<'a, Result<Option<NativeContinuationPin>, NativeContinuationStoreError>> {
        Box::pin(async { Ok(None) })
    }

    fn record<'a>(
        &'a self,
        _: NativeContinuationPin,
    ) -> BoxFuture<'a, Result<(), NativeContinuationStoreError>> {
        Box::pin(async { Ok(()) })
    }
}

enum RejectedContinuation {
    OwnershipMismatch,
    InvalidData,
}

impl NativeContinuationPort for RejectedContinuation {
    fn resolve<'a>(
        &'a self,
        _: &'a ClientApiKeyId,
        _: &'a PreviousResponseId,
    ) -> BoxFuture<'a, Result<Option<NativeContinuationPin>, NativeContinuationStoreError>> {
        Box::pin(async move {
            Err(match self {
                Self::OwnershipMismatch => NativeContinuationStoreError::ownership_mismatch(),
                Self::InvalidData => NativeContinuationStoreError::invalid_data("invalid record"),
            })
        })
    }

    fn record<'a>(
        &'a self,
        _: NativeContinuationPin,
    ) -> BoxFuture<'a, Result<(), NativeContinuationStoreError>> {
        Box::pin(async { Ok(()) })
    }
}

fn account_scope(provider: &ProviderKind, account_id: &str) -> Arc<FrozenAccountScope> {
    Arc::new(FrozenAccountScope::new(
        Arc::new(RuntimeAccountDirectory::new(BTreeMap::from([(
            ProviderAccountId::new(account_id).expect("account ID"),
            RuntimeAccount::new(provider.clone(), BTreeSet::new()),
        )]))),
        ClientRoutingScope::all_accounts(),
    ))
}

fn probe_snapshot() -> RuntimeSnapshot {
    let provider = ProviderKind::new("openai").expect("provider kind");
    let capabilities =
        ModelCapabilities::new(BTreeSet::from([OperationKind::Generate]), Some(16_000));
    RuntimeSnapshot::new(
        ConfigRevision::new(1).expect("config revision"),
        gateway_core::settings::SettingsValues::new(1, "smart", Default::default(), None, None),
        vec![provider.clone()],
        vec![ProviderModel::new(
            provider,
            UpstreamModelId::new("gpt-probe").expect("model ID"),
            capabilities,
        )],
        Vec::new(),
    )
    .expect("probe snapshot")
}

fn client_snapshot() -> RuntimeSnapshot {
    let provider = ProviderKind::new("openai").expect("provider kind");
    RuntimeSnapshot::new(
        ConfigRevision::new(1).expect("config revision"),
        gateway_core::settings::SettingsValues::new(1, "smart", Default::default(), None, None),
        vec![provider.clone()],
        Vec::new(),
        vec![ClientPolicy::new(
            ClientApiKeyId::new("key_usage_test").expect("client API key ID"),
            PlaintextClientApiKey::new("sk_usage_test").expect("plaintext client API key"),
            account_scope(&provider, "acct_usage"),
            true,
            RateLimits::unlimited(),
        )],
    )
    .expect("client snapshot")
}

fn start_snapshot() -> RuntimeSnapshot {
    start_snapshot_with_policy(1, true, RateLimits::unlimited(), FastMode::Default)
}

fn start_snapshot_with_policy(
    revision: u64,
    enabled: bool,
    limits: RateLimits,
    fast_mode: FastMode,
) -> RuntimeSnapshot {
    start_snapshot_with_image_policy(revision, enabled, limits, fast_mode, true)
}

fn start_snapshot_with_image_policy(
    revision: u64,
    enabled: bool,
    limits: RateLimits,
    fast_mode: FastMode,
    allow_image_generation: bool,
) -> RuntimeSnapshot {
    let provider = ProviderKind::new("openai").expect("provider kind");
    let capabilities =
        ModelCapabilities::new(BTreeSet::from([OperationKind::Generate]), Some(16_000));
    RuntimeSnapshot::new(
        ConfigRevision::new(revision).expect("config revision"),
        gateway_core::settings::SettingsValues::new(1, "smart", Default::default(), None, None),
        vec![provider.clone()],
        vec![ProviderModel::new(
            provider.clone(),
            UpstreamModelId::new("gpt-start").expect("model ID"),
            capabilities,
        )],
        vec![ClientPolicy::new(
            ClientApiKeyId::new("key_start_test").expect("client API key ID"),
            PlaintextClientApiKey::new("sk_start_test").expect("plaintext client API key"),
            Arc::new(
                account_scope(&provider, "acct_start")
                    .as_ref()
                    .clone()
                    .with_fast_mode_override(Some(fast_mode))
                    .with_permissions(gateway_core::account::GroupPermissions {
                        image_generation: allow_image_generation,
                        ..Default::default()
                    }),
            ),
            enabled,
            limits,
        )],
    )
    .expect("start snapshot")
}

fn probe_operation() -> Operation {
    let body = json!({
        "model": "gpt-probe",
        "input": [{"type": "message", "role": "user", "content": "ping"}],
    });
    Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object("openai", body.as_object().expect("request object").clone())
            .expect("OpenAI payload"),
    ))
}

fn start_operation() -> Operation {
    start_operation_for_model("gpt-start")
}

fn start_operation_for_model(model: &str) -> Operation {
    let body = json!({
        "model": model,
        "input": [{"type": "message", "role": "user", "content": "ping"}],
    });
    Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object("openai", body.as_object().expect("request object").clone())
            .expect("OpenAI payload"),
    ))
}

#[derive(Default)]
struct BoundedAdmissions {
    active: Mutex<BTreeSet<ModelRequestId>>,
    waiting: gateway_core::concurrency::ConcurrencyWaitQueue<ClientApiKeyId>,
    granted: AtomicUsize,
    rpm_exhausted: AtomicBool,
    acquisition_gate: Mutex<Option<oneshot::Receiver<()>>>,
    initial_ttl: Mutex<Option<Duration>>,
}

#[derive(Default)]
struct QueuedAccountProvider {
    waiting: gateway_core::concurrency::ConcurrencyWaitQueue<&'static str>,
}

#[async_trait]
impl Provider for QueuedAccountProvider {
    fn name(&self) -> &'static str {
        "openai"
    }

    fn catalog_generation(&self) -> ProviderCatalogGeneration {
        ProviderCatalogGeneration::default()
    }

    async fn query_model_capabilities(
        &self,
    ) -> Result<Vec<ProviderModelCapabilities>, ProviderError> {
        Ok(Vec::new())
    }

    async fn execute(
        self: Arc<Self>,
        _: ProviderRequest,
        context: AttemptContext,
    ) -> Result<ProviderStream, ProviderError> {
        let mut waiting = gateway_core::concurrency::CapacityWait::new(
            &self.waiting,
            context.account_selection_policy().queue_policy(),
            context.deadline().at(),
            context.concurrency_wait_budget(),
        );
        loop {
            waiting.wait(&["account"]).await.map_err(|error| {
                ProviderError::new(error.provider_kind(), UpstreamSendState::NotSent)
            })?;
        }
    }
}

#[test]
fn account_wait_starts_its_own_budget_after_client_admission() {
    use futures::FutureExt;
    block_on(async {
        let admissions = Arc::new(BoundedAdmissions::default());
        let snapshot = start_snapshot_with_policy(
            1,
            true,
            RateLimits {
                max_concurrency: 1,
                requests_per_minute: 0,
            },
            FastMode::Default,
        );
        let settings = snapshot
            .settings()
            .clone()
            .with_concurrency_queues(1, 1, 1, 2, false);
        let snapshot = snapshot.with_settings(&settings).unwrap();
        let service = DefaultExecutionService::new(
            RuntimeSnapshotHandle::new(snapshot),
            Arc::new(TrackingExecutionStore::default()),
            ProviderRegistry::new(
                [Arc::new(QueuedAccountProvider::default()) as Arc<dyn Provider>],
            )
            .unwrap(),
            admissions.clone(),
            Arc::new(UnusedContinuation),
            Arc::new(RecordingClientApiKeyUsage::default()),
            Arc::new(crate::RecordingDiagnostics::default()),
        );
        let running = service
            .start(request(&service, ClientTransport::HttpSse))
            .await
            .unwrap();
        let mut queued = service.start(request(&service, ClientTransport::HttpSse));
        assert!(queued.as_mut().now_or_never().is_none());
        futures_timer::Delay::new(Duration::from_millis(200)).await;
        drop(running);
        let mut started = queued.await.unwrap();
        let account_started = Instant::now();
        let error = started.session.collect_uncommitted().await.unwrap_err();
        assert!(
            matches!(
                error,
                EngineError::Provider(ref error)
                    if error.kind() == ProviderErrorKind::ConcurrencyQueueTimeout
            ),
            "{error:?}"
        );
        assert!(
            account_started.elapsed() >= Duration::from_secs(2),
            "账号排队应获得独立的两秒预算"
        );
        assert!(admissions.active.lock().unwrap().is_empty());
    });
}

impl BoundedAdmissions {
    fn hold_acquisition(&self) -> oneshot::Sender<()> {
        let (release, gate) = oneshot::channel();
        *self.acquisition_gate.lock().unwrap() = Some(gate);
        release
    }

    fn remove(&self, key: &ClientApiKeyId, id: &ModelRequestId) -> bool {
        let removed = self.active.lock().unwrap().remove(id);
        if removed {
            self.waiting.notify_capacity_available(key);
        }
        removed
    }
}

impl ClientAdmissionPort for BoundedAdmissions {
    fn admission_wait_queue(
        &self,
    ) -> gateway_core::concurrency::ConcurrencyWaitQueue<ClientApiKeyId> {
        self.waiting.clone()
    }

    fn abandon(&self, key: &ClientApiKeyId, id: &ModelRequestId) {
        self.remove(key, id);
    }

    fn maintain(
        &self,
        _: &ClientApiKeyId,
        _: &ModelRequestId,
        _: gateway_core::lifecycle::Deadline,
        initial_ttl: Option<Duration>,
        _: gateway_core::lifecycle::CancellationToken,
    ) -> Box<dyn gateway_core::lifecycle::LeaseGuard> {
        *self.initial_ttl.lock().unwrap() = initial_ttl;
        Box::new(())
    }

    fn admit(
        &self,
        request: ClientAdmissionRequest,
    ) -> BoxFuture<'_, Result<ClientAdmissionDecision, ClientAdmissionError>> {
        Box::pin(async move {
            use gateway_core::engine::admission::ClientAdmissionRejection;
            if self.rpm_exhausted.load(Ordering::SeqCst) {
                return Ok(ClientAdmissionDecision::Rejected(
                    ClientAdmissionRejection::RateLimited,
                ));
            }
            {
                let mut active = self.active.lock().unwrap();
                if !request.allow_concurrency_acquire
                    || (request.limits.max_concurrency > 0
                        && active.len() as u64 >= request.limits.max_concurrency)
                {
                    return Ok(ClientAdmissionDecision::Rejected(
                        ClientAdmissionRejection::ConcurrencyLimited,
                    ));
                }
                active.insert(request.model_request_id);
            }
            self.granted.fetch_add(1, Ordering::SeqCst);
            let gate = self.acquisition_gate.lock().unwrap().take();
            if let Some(gate) = gate {
                gate.await.expect("admission gate");
            }
            Ok(ClientAdmissionDecision::Granted)
        })
    }

    fn release<'a>(
        &'a self,
        key: &'a ClientApiKeyId,
        id: &'a ModelRequestId,
    ) -> BoxFuture<'a, Result<bool, ClientAdmissionError>> {
        Box::pin(async move { Ok(self.remove(key, id)) })
    }

    fn restore(
        &self,
        _: ClientAdmissionRecovery,
    ) -> BoxFuture<'_, Result<ClientAdmissionRestoreResult, ClientAdmissionError>> {
        Box::pin(async { Ok(ClientAdmissionRestoreResult::default()) })
    }
}

fn queue_service(
    max_concurrency: u64,
    max_waiting: u32,
    timeout: Duration,
) -> (
    DefaultExecutionService,
    Arc<BoundedAdmissions>,
    Arc<TrackingExecutionStore>,
) {
    let admissions = Arc::new(BoundedAdmissions::default());
    let snapshot = start_snapshot_with_policy(
        1,
        true,
        RateLimits {
            max_concurrency,
            requests_per_minute: 0,
        },
        FastMode::Default,
    );
    let settings = snapshot.settings().clone().with_concurrency_queues(
        max_waiting,
        0,
        u32::try_from(timeout.as_secs()).unwrap(),
        30,
        false,
    );
    let snapshot = snapshot.with_settings(&settings).unwrap();
    let store = Arc::new(TrackingExecutionStore::default());
    let service = DefaultExecutionService::new(
        RuntimeSnapshotHandle::new(snapshot),
        store.clone(),
        ProviderRegistry::default(),
        admissions.clone(),
        Arc::new(UnusedContinuation),
        Arc::new(RecordingClientApiKeyUsage::default()),
        Arc::new(crate::RecordingDiagnostics::default()),
    );
    (service, admissions, store)
}

fn assert_key_limits(store: &TrackingExecutionStore, kinds: &[&str]) {
    let rejected = store.entry_rejections.lock().unwrap();
    assert_eq!(rejected.len(), kinds.len());
    for (rejection, kind) in rejected.iter().zip(kinds) {
        let gateway_core::engine::EntryRejection::KeyLimit {
            request,
            limit,
            completed_at,
        } = rejection
        else {
            panic!("expected a key limit rejection");
        };
        assert_eq!(limit.error_kind(), *kind);
        assert!(request.admission_decision_ms.is_some());
        assert!(request.requested_model.is_some());
        assert!(*completed_at >= request.started_at);
        assert!(
            !store
                .requests
                .lock()
                .unwrap()
                .iter()
                .any(|accepted| accepted.id == request.id)
        );
    }
}

#[test]
fn client_queue_allows_five_running_five_waiting_and_rejects_the_eleventh() {
    use futures::FutureExt;
    block_on(async {
        let (service, admissions, store) = queue_service(5, 5, Duration::from_secs(2));
        let mut running = Vec::new();
        for _ in 0..5 {
            running.push(
                service
                    .start(request(&service, ClientTransport::HttpSse))
                    .await
                    .unwrap(),
            );
        }
        let mut waiting = Vec::new();
        for _ in 0..5 {
            let mut future = service.start(request(&service, ClientTransport::HttpSse));
            assert!(future.as_mut().now_or_never().is_none());
            waiting.push(future);
        }
        let rejected = service
            .start(request(&service, ClientTransport::HttpSse))
            .await
            .err()
            .unwrap();
        assert_eq!(rejected.kind(), GatewayErrorKind::ConcurrencyQueueFull);
        assert_key_limits(&store, &["key_concurrency_queue_full"]);
        assert_eq!(
            admissions.granted.load(Ordering::SeqCst),
            5,
            "waiting must not consume admission/RPM"
        );
        drop(running.remove(0));
        let first = waiting
            .remove(0)
            .now_or_never()
            .expect("the queue head should retry immediately after release")
            .unwrap();
        assert_eq!(admissions.active.lock().unwrap().len(), 5);
        assert_eq!(admissions.granted.load(Ordering::SeqCst), 6);
        assert!(waiting[0].as_mut().now_or_never().is_none());
        drop((first, waiting, running));
        assert!(admissions.active.lock().unwrap().is_empty());
    });
}

#[test]
fn cancelled_waiter_releases_its_place_and_new_requests_do_not_overtake_fifo() {
    use futures::FutureExt;
    block_on(async {
        let (service, admissions, _) = queue_service(1, 2, Duration::from_secs(2));
        let running = service
            .start(request(&service, ClientTransport::WebSocket))
            .await
            .unwrap();
        let mut first = service.start(request(&service, ClientTransport::WebSocket));
        let mut cancelled = service.start(request(&service, ClientTransport::WebSocket));
        assert!(first.as_mut().now_or_never().is_none());
        assert!(cancelled.as_mut().now_or_never().is_none());
        drop(cancelled);
        drop(running);
        let mut later = service.start(request(&service, ClientTransport::WebSocket));
        assert!(
            later.as_mut().now_or_never().is_none(),
            "a newly freed slot belongs to the existing queue head"
        );
        let first = first.await.unwrap();
        assert_eq!(admissions.granted.load(Ordering::SeqCst), 2);
        drop(first);
        let later = later.await.unwrap();
        drop(later);
        assert!(admissions.active.lock().unwrap().is_empty());
    });
}

#[test]
fn cancelling_a_queued_key_request_reclaims_its_place_before_the_next_admission() {
    block_on(async {
        for at_head in [true, false] {
            let (service, admissions, _) = queue_service(1, 2, Duration::from_secs(2));
            let running = service
                .start(request(&service, ClientTransport::HttpSse))
                .await
                .unwrap();
            let mut other = service.start(request(&service, ClientTransport::HttpSse));
            let req = request(&service, ClientTransport::HttpSse);
            let prepared = service.prepare_execution(req.client).await.unwrap();
            let cancellation = prepared.cancellation();
            let mut queued = service.start_prepared(
                prepared,
                gateway_core::engine::execution::PreparedExecutionRequest {
                    public_model: req.public_model,
                    operation: req.operation,
                    metadata: req.metadata,
                },
            );
            if !at_head {
                assert!(futures::poll!(other.as_mut()).is_pending());
            }
            assert!(futures::poll!(queued.as_mut()).is_pending());
            if at_head {
                assert!(futures::poll!(other.as_mut()).is_pending());
            }

            cancellation.cancel();
            assert!(matches!(
                futures::poll!(queued.as_mut()),
                std::task::Poll::Ready(Err(error)) if error.kind() == GatewayErrorKind::Cancelled
            ));
            let mut replacement = service.start(request(&service, ClientTransport::HttpSse));
            assert!(futures::poll!(replacement.as_mut()).is_pending());
            assert_eq!(admissions.granted.load(Ordering::SeqCst), 1);
            drop(running);
            let first = other.await.unwrap();
            assert!(futures::poll!(replacement.as_mut()).is_pending());
            drop(first);
            drop(replacement.await.unwrap());
            assert_eq!(admissions.granted.load(Ordering::SeqCst), 3);
        }
    });
}

#[test]
fn queue_timeout_and_rpm_rejection_leave_no_new_admission() {
    block_on(async {
        let (service, admissions, store) = queue_service(1, 1, Duration::from_secs(1));
        let running = service
            .start(request(&service, ClientTransport::HttpJson))
            .await
            .unwrap();
        let timeout = service
            .start(request(&service, ClientTransport::HttpJson))
            .await
            .err()
            .unwrap();
        assert_eq!(timeout.kind(), GatewayErrorKind::ConcurrencyQueueTimeout);
        admissions.rpm_exhausted.store(true, Ordering::SeqCst);
        let limited = service
            .start(request(&service, ClientTransport::HttpJson))
            .await
            .err()
            .unwrap();
        assert_eq!(limited.kind(), GatewayErrorKind::KeyRateLimited);
        assert_key_limits(
            &store,
            &["key_concurrency_queue_timeout", "key_rate_limited"],
        );
        assert_eq!(admissions.granted.load(Ordering::SeqCst), 1);
        drop(running);
    });
}

#[test]
fn disabled_key_queue_reports_the_concurrency_limit() {
    block_on(async {
        let (service, admissions, store) = queue_service(1, 0, Duration::from_secs(1));
        let running = service
            .start(request(&service, ClientTransport::HttpJson))
            .await
            .unwrap();
        let rejected = service
            .start(request(&service, ClientTransport::HttpJson))
            .await
            .err()
            .unwrap();
        assert_eq!(rejected.kind(), GatewayErrorKind::KeyConcurrencyLimited);
        assert_key_limits(&store, &["key_concurrency_limited"]);
        assert_eq!(admissions.granted.load(Ordering::SeqCst), 1);
        drop(running);
    });
}

#[test]
fn drain_removes_waiting_requests_before_the_active_slot_is_released() {
    block_on(async {
        let (service, admissions, _) = queue_service(1, 1, Duration::from_secs(60));
        let running = service
            .start(request(&service, ClientTransport::HttpJson))
            .await
            .unwrap();
        let mut waiting = service.start(request(&service, ClientTransport::HttpSse));
        assert!(futures::poll!(waiting.as_mut()).is_pending());
        let mut drain = std::pin::pin!(service.drain_executions());
        assert!(futures::poll!(drain.as_mut()).is_pending());
        assert!(
            matches!(futures::poll!(waiting.as_mut()), std::task::Poll::Ready(Err(error)) if error.kind() == GatewayErrorKind::ProviderInfrastructureUnavailable)
        );
        assert_eq!(admissions.granted.load(Ordering::SeqCst), 1);
        assert_eq!(admissions.active.lock().unwrap().len(), 1);
        drop(running);
        assert!(futures::poll!(drain.as_mut()).is_ready());
    });
}

#[test]
fn client_lease_maintenance_discounts_the_time_waiting_for_the_grant_reply() {
    use gateway_core::lifecycle::REQUEST_LEASE_TTL;

    block_on(async {
        let (service, admissions, _) = queue_service(1, 0, Duration::from_secs(1));
        let reply = admissions.hold_acquisition();
        let started = Instant::now();
        let mut pending = service.start(request(&service, ClientTransport::HttpSse));
        assert!(futures::poll!(pending.as_mut()).is_pending());
        assert!(admissions.initial_ttl.lock().unwrap().is_none());
        let held = Instant::now();
        futures_timer::Delay::new(Duration::from_millis(5)).await;
        let elapsed = held.elapsed();
        reply.send(()).unwrap();
        let _running = pending.await.unwrap();
        let initial = admissions.initial_ttl.lock().unwrap().unwrap();
        assert!(initial <= REQUEST_LEASE_TTL - elapsed);
        assert!(initial >= REQUEST_LEASE_TTL - started.elapsed());
    });
}

#[test]
fn shutdown_waits_for_both_pending_admission_and_running_execution() {
    block_on(async {
        let (service, admissions, _) = queue_service(2, 0, Duration::from_secs(1));
        let running = service
            .start(request(&service, ClientTransport::HttpJson))
            .await
            .unwrap();
        let _reply = admissions.hold_acquisition();
        let mut pending = service.start(request(&service, ClientTransport::HttpSse));
        assert!(futures::poll!(pending.as_mut()).is_pending());
        assert_eq!(admissions.active.lock().unwrap().len(), 2);

        let mut shutdown = std::pin::pin!(service.shutdown_executions());
        assert!(futures::poll!(shutdown.as_mut()).is_pending());
        assert!(matches!(pending.await, Err(error) if error.kind() == GatewayErrorKind::Cancelled));
        assert_eq!(admissions.active.lock().unwrap().len(), 1);
        assert!(futures::poll!(shutdown.as_mut()).is_pending());
        drop(running);
        assert!(futures::poll!(shutdown.as_mut()).is_ready());
        assert!(admissions.active.lock().unwrap().is_empty());
    });
}

#[test]
fn cancelling_pending_admission_cleans_up_a_slot_acquired_before_the_reply() {
    use futures::FutureExt;
    let (service, admissions, _) = queue_service(1, 1, Duration::from_secs(2));
    let _reply = admissions.hold_acquisition();
    let mut pending = service.start(request(&service, ClientTransport::HttpSse));
    assert!(pending.as_mut().now_or_never().is_none());
    assert_eq!(admissions.active.lock().unwrap().len(), 1);
    drop(pending);
    assert!(admissions.active.lock().unwrap().is_empty());
}

#[test]
fn reused_websocket_client_gets_group_fast_policy_from_each_new_request_snapshot() {
    let snapshots = RuntimeSnapshotHandle::new(start_snapshot());
    let admissions = Arc::new(Admissions::default());
    let provider = Arc::new(ChargedProvider::default());
    let service = DefaultExecutionService::new(
        snapshots.clone(),
        Arc::new(TrackingExecutionStore::default()),
        ProviderRegistry::new([provider.clone() as Arc<dyn Provider>]).unwrap(),
        admissions,
        Arc::new(UnusedContinuation),
        Arc::new(RecordingClientApiKeyUsage::default()),
        Arc::new(crate::RecordingDiagnostics::default()),
    );
    let client = service.authenticate("sk_start_test").unwrap();
    for (revision, fast_mode) in [
        (2, FastMode::Enabled),
        (3, FastMode::Disabled),
        (4, FastMode::Default),
    ] {
        snapshots.publish(start_snapshot_with_policy(
            revision,
            true,
            RateLimits::unlimited(),
            fast_mode,
        ));
        let mut next = request(&service, ClientTransport::WebSocket);
        next.client = client.clone();
        let mut started = block_on(service.start(next)).unwrap();
        block_on(started.session.collect_uncommitted()).unwrap();
        block_on(started.session.detach_finalize());
    }
    assert_eq!(
        *provider.policies.lock().unwrap(),
        vec![FastMode::Enabled, FastMode::Disabled, FastMode::Default]
    );
}

#[test]
fn request_settings_recompute_routing_and_admission_without_changing_sibling_or_published_snapshot()
{
    block_on(async {
        let limits = RateLimits {
            max_concurrency: 3,
            requests_per_minute: 9,
        };
        let snapshot = start_snapshot_with_policy(1, true, limits, FastMode::Disabled);
        let settings = snapshot
            .settings()
            .clone()
            .with_concurrency_queues(0, 0, 30, 30, false);
        let snapshot = snapshot.with_settings(&settings).unwrap();
        let snapshots = RuntimeSnapshotHandle::new(snapshot);
        let admissions = Arc::new(Admissions::default());
        let provider = Arc::new(ChargedProvider::default());
        let service = DefaultExecutionService::new(
            snapshots.clone(),
            Arc::new(TrackingExecutionStore::default()),
            ProviderRegistry::new([provider.clone() as Arc<dyn Provider>]).unwrap(),
            admissions.clone(),
            Arc::new(UnusedContinuation),
            Arc::new(RecordingClientApiKeyUsage::default()),
            Arc::new(crate::RecordingDiagnostics::default()),
        );
        let client = service.authenticate("sk_start_test").unwrap();
        let mut modified = service.prepare_verified_execution(client.clone()).unwrap();
        let sibling = service.prepare_verified_execution(client).unwrap();
        let baseline = sibling.request_settings().execution_values().unwrap();
        let mut settings =
            serde_json::to_value(modified.request_settings().execution_values().unwrap()).unwrap();
        settings["runtime"]["model_mappings"] = json!({"request-alias":"gpt-start"});
        settings["runtime"]["max_account_rotations"] = json!(0);
        settings["runtime"]["request_profiles"] = json!({"openai":{"identity":"request-local"}});
        settings["fast_mode"] = json!("default");
        settings["client_limits"] = json!({"max_concurrency":0,"requests_per_minute":0});
        settings["timeout_ms"] = json!(120_000);
        let settings = modified
            .request_settings()
            .replace_execution(
                &serde_json::from_value(settings).unwrap(),
                "settings-plugin",
            )
            .unwrap();
        modified.apply_settings(&settings).unwrap();
        assert_eq!(
            modified
                .deadline_at()
                .at()
                .unwrap()
                .duration_since(modified.started_at())
                .unwrap(),
            Duration::from_secs(120)
        );
        assert_eq!(
            modified.client().snapshot().mapped_model("request-alias"),
            "gpt-start"
        );
        assert_eq!(
            sibling.request_settings().execution_values().unwrap(),
            baseline
        );
        assert_eq!(
            serde_json::to_value(
                modified
                    .client()
                    .policy()
                    .account_scope()
                    .request_profiles()
            )
            .unwrap(),
            json!({"openai":{"identity":"request-local"}})
        );
        assert!(
            sibling
                .client()
                .policy()
                .account_scope()
                .request_profiles()
                .is_empty()
        );
        assert_eq!(
            sibling.client().snapshot().mapped_model("request-alias"),
            "request-alias"
        );
        assert_eq!(
            snapshots.acquire().unwrap().mapped_model("request-alias"),
            "request-alias"
        );
        assert_eq!(
            modified.client().snapshot().revision(),
            sibling.client().snapshot().revision()
        );
        for (prepared, model) in [(modified, "request-alias"), (sibling, "gpt-start")] {
            let input = request(&service, ClientTransport::HttpJson);
            let mut started = service
                .start_prepared(
                    prepared,
                    gateway_core::engine::execution::PreparedExecutionRequest {
                        public_model: PublicModelId::new(model).unwrap(),
                        operation: input.operation,
                        metadata: input.metadata,
                    },
                )
                .await
                .unwrap();
            started.session.collect_uncommitted().await.unwrap();
            started.session.detach_finalize().await;
        }
        assert_eq!(
            *provider.policies.lock().unwrap(),
            vec![FastMode::Default, FastMode::Disabled]
        );
        assert_eq!(
            *admissions.limits.lock().unwrap(),
            vec![RateLimits::unlimited(), limits]
        );
    });
}

#[test]
fn invalid_request_settings_leave_the_prepared_execution_unchanged() {
    use gateway_core::routing::request_settings::ExecutionSettings;

    let service = service(Arc::new(Admissions::default()), Arc::new(Budget::default()));
    let client = service.authenticate("sk_start_test").unwrap();
    let prepared = service.prepare_verified_execution(client).unwrap();
    let baseline = prepared.request_settings().execution_values().unwrap();
    let mut incomplete = serde_json::to_value(&baseline).unwrap();
    incomplete["runtime"]
        .as_object_mut()
        .unwrap()
        .remove("openai_request_settings");
    assert!(serde_json::from_value::<ExecutionSettings>(incomplete).is_err());
    let mut invalid = serde_json::to_value(&baseline).unwrap();
    invalid["runtime"]["responses_max_decompressed_body_bytes"] = json!(0);
    invalid["fast_mode"] = json!("disabled");
    assert!(
        prepared
            .request_settings()
            .replace_execution(&serde_json::from_value(invalid).unwrap(), "settings-plugin")
            .is_err()
    );
    assert_eq!(
        prepared.request_settings().execution_values().unwrap(),
        baseline
    );
}

#[test]
fn execution_settings_must_match_the_prepared_key() {
    use gateway_core::routing::request_settings::RequestSettings;

    let service = service(Arc::new(Admissions::default()), Arc::new(Budget::default()));
    let client = service.authenticate("sk_start_test").unwrap();
    let mut prepared = service.prepare_verified_execution(client).unwrap();
    let baseline = prepared.request_settings().execution_values().unwrap();
    let snapshot = prepared.client().snapshot().clone();
    let settings = RequestSettings::new(snapshot.clone())
        .replace(
            baseline
                .runtime
                .clone()
                .with_responses_max_decompressed_body_bytes(1024),
            "settings-plugin",
        )
        .unwrap();
    let other_key = ClientApiKeyId::new("other-key").unwrap();
    for settings in [
        settings.clone(),
        settings.with_execution(
            &ClientPolicy::new(
                other_key,
                prepared.client().policy().plaintext_key().clone(),
                prepared.client().policy().account_scope().clone(),
                true,
                RateLimits::unlimited(),
            ),
            baseline.timeout_ms,
        ),
    ] {
        assert!(prepared.apply_settings(&settings).is_err());
        assert!(Arc::ptr_eq(prepared.client().snapshot(), &snapshot));
        assert_eq!(
            prepared.request_settings().execution_values().unwrap(),
            baseline
        );
        assert!(prepared.client().request_settings().is_none());
    }
}

#[test]
fn repeated_connection_failures_never_block_later_requests_for_the_provider() {
    let store = Arc::new(TrackingExecutionStore::default());
    let service = DefaultExecutionService::new(
        RuntimeSnapshotHandle::new(client_snapshot()),
        store.clone(),
        ProviderRegistry::new([Arc::new(ColdFailingProvider {
            requested_model: None,
        }) as Arc<dyn Provider>])
        .expect("provider registry"),
        Arc::new(UnusedAdmissions),
        Arc::new(UnusedContinuation),
        Arc::new(RecordingClientApiKeyUsage::default()),
        Arc::new(crate::RecordingDiagnostics::default()),
    );
    for _ in 0..5 {
        let client = service
            .authenticate("sk_usage_test")
            .expect("authenticated client");
        let operation = Operation::GenerateImage(ImageRequest::from_raw_json(
            ImageRequestKind::Generation,
            RawJsonPayload::new(
                "openai",
                Bytes::from_static(br#"{"model":"gpt-image-2","prompt":"hello"}"#),
            )
            .expect("image payload"),
        ));

        let mut started = block_on(service.start_provider_endpoint(StartProviderExecution {
            client,
            provider: ProviderKind::new("openai").expect("provider"),
            upstream_model: None,
            operation,
            metadata: ExecutionRequestMetadata {
                protocol: "openai".to_owned(),
                endpoint: "/v1/images/generations".to_owned(),
                transport: ClientTransport::HttpJson,
                stream: false,
                client_ip: None,
                user_agent: None,
                previous_response_id: None,
            },
        }))
        .expect("provider endpoint request should start without a text catalog entry");

        let _error = block_on(started.session.collect_uncommitted())
            .expect_err("the cold provider stops execution after persistence");
    }
    assert_eq!(store.requests.lock().unwrap().len(), 5);
    assert!(store.entry_rejections.lock().unwrap().is_empty());
}

#[test]
fn entry_settings_freeze_authentication_and_rebase_only_explicit_overrides() {
    block_on(async {
        use gateway_core::routing::request_settings::RequestSettings;
        let snapshots = RuntimeSnapshotHandle::new(start_snapshot());
        let service = DefaultExecutionService::new(
            snapshots.clone(),
            Arc::new(TrackingExecutionStore::default()),
            ProviderRegistry::default(),
            Arc::new(UnusedAdmissions),
            Arc::new(UnusedContinuation),
            Arc::new(RecordingClientApiKeyUsage::default()),
            Arc::new(crate::RecordingDiagnostics::default()),
        );
        let baseline = service.request_settings().unwrap();
        let mut values = serde_json::to_value(baseline.values()).unwrap();
        values["responses_max_decompressed_body_bytes"] = json!(1024);
        values["max_account_rotations"] = json!(0);
        let first = baseline
            .replace(serde_json::from_value(values).unwrap(), "first")
            .unwrap();
        let mut values = serde_json::to_value(first.values()).unwrap();
        values["responses_max_decompressed_body_bytes"] = json!(2048);
        values["min_codex_cli_version"] = json!("0.40.0");
        let second = first
            .replace(serde_json::from_value(values).unwrap(), "second")
            .unwrap();
        let mut values = serde_json::to_value(second.values()).unwrap();
        values["min_codex_cli_version"] = Value::Null;
        let second = second
            .replace(serde_json::from_value(values).unwrap(), "second")
            .unwrap();
        let source = second.inspect();
        assert_eq!(
            source["overrides"]["max_account_rotations"]["instance_id"],
            "first"
        );
        assert_eq!(
            source["overrides"]["responses_max_decompressed_body_bytes"]["instance_id"],
            "second"
        );
        assert!(source["overrides"]["min_codex_cli_version"]["value"].is_null());
        assert_eq!(
            first.snapshot().responses_max_decompressed_body_bytes(),
            1024
        );
        assert_eq!(
            baseline.snapshot().responses_max_decompressed_body_bytes(),
            64 * 1024 * 1024
        );
        let request = ClientAuthenticationRequest::bearer("sk_start_test")
            .unwrap()
            .with_settings(second.clone());
        let client = service.authenticate_request(request).await.unwrap();
        snapshots.publish(start_snapshot_with_policy(
            2,
            true,
            RateLimits {
                max_concurrency: 7,
                requests_per_minute: 17,
            },
            FastMode::Disabled,
        ));
        let prepared = service.prepare_execution(client.clone()).await.unwrap();
        assert_eq!(prepared.client().snapshot().revision().get(), 1);
        assert_eq!(
            prepared
                .request_settings()
                .execution_values()
                .unwrap()
                .runtime,
            second.values().clone()
        );
        let fresh = second
            .rebase(service.request_settings().unwrap().snapshot())
            .unwrap();
        let prepared = service
            .prepare_execution(client.with_request_settings(fresh))
            .await
            .unwrap();
        assert_eq!(prepared.client().snapshot().revision().get(), 2);
        assert_eq!(
            prepared
                .request_settings()
                .execution_values()
                .unwrap()
                .client_limits
                .max_concurrency,
            7
        );
        assert_eq!(
            prepared
                .request_settings()
                .execution_values()
                .unwrap()
                .fast_mode,
            Some(FastMode::Disabled)
        );
        assert_eq!(
            prepared
                .client()
                .snapshot()
                .responses_max_decompressed_body_bytes(),
            2048
        );
        let original = RequestSettings::new(snapshots.acquire().unwrap());
        assert_eq!(
            original.snapshot().responses_max_decompressed_body_bytes(),
            64 * 1024 * 1024
        );
    });
}

#[test]
fn unchanged_and_precompiled_request_settings_reuse_the_frozen_snapshot() {
    use gateway_core::routing::request_settings::RequestSettings;

    let snapshot = Arc::new(start_snapshot());
    let baseline = RequestSettings::new(snapshot.clone());
    let unchanged = baseline
        .replace(baseline.values().clone(), "pass-through")
        .unwrap();
    assert!(Arc::ptr_eq(&snapshot, &unchanged.snapshot()));
    assert!(
        unchanged.inspect()["overrides"]
            .as_object()
            .unwrap()
            .is_empty()
    );

    let fresh = Arc::new(start_snapshot_with_policy(
        2,
        true,
        RateLimits::unlimited(),
        FastMode::Disabled,
    ));
    let rebased = unchanged.rebase(fresh.clone()).unwrap();
    assert!(Arc::ptr_eq(&fresh, &rebased.snapshot()));
    let values = rebased
        .values()
        .clone()
        .with_responses_max_decompressed_body_bytes(1024);
    let changed = rebased.replace(values, "settings-plugin").unwrap();
    assert!(Arc::ptr_eq(
        &changed.snapshot(),
        &changed.rebase(fresh).unwrap().snapshot()
    ));

    let service = DefaultExecutionService::new(
        RuntimeSnapshotHandle::new(start_snapshot()),
        Arc::new(TrackingExecutionStore::default()),
        ProviderRegistry::default(),
        Arc::new(UnusedAdmissions),
        Arc::new(UnusedContinuation),
        Arc::new(RecordingClientApiKeyUsage::default()),
        Arc::new(crate::RecordingDiagnostics::default()),
    );
    let client = service.authenticate("sk_start_test").unwrap();
    let mut prepared = service.prepare_verified_execution(client).unwrap();
    let mut settings = prepared.request_settings().execution_values().unwrap();
    let original = prepared.request_settings();
    let policy_scope = prepared.client().policy().account_scope().clone();
    let deadline = prepared.deadline_at();
    prepared.apply_settings(&original).unwrap();
    assert!(Arc::ptr_eq(
        prepared.client().snapshot(),
        &original.snapshot()
    ));
    assert!(Arc::ptr_eq(
        prepared.client().policy().account_scope(),
        &policy_scope
    ));
    assert_eq!(prepared.deadline_at(), deadline);
    settings.runtime = settings
        .runtime
        .with_responses_max_decompressed_body_bytes(1024);
    let changed = original
        .replace_execution(&settings, "settings-plugin")
        .unwrap();
    prepared.apply_settings(&changed).unwrap();
    assert!(Arc::ptr_eq(
        prepared.client().snapshot(),
        &changed.snapshot()
    ));
    assert_eq!(
        prepared.request_settings().execution_values().unwrap(),
        settings
    );
}

#[test]
fn child_settings_recompute_key_scope_without_inheriting_parent_defaults() {
    block_on(async {
        use gateway_core::{
            account::OpaqueProviderData, routing::request_settings::RequestSettings,
        };
        let provider = ProviderKind::new("openai").unwrap();
        let profiles = |name: &str| {
            BTreeMap::from([(
                provider.clone(),
                OpaqueProviderData::new(json!({"identity":name}).as_object().unwrap().clone()),
            )])
        };
        let original = start_snapshot();
        let parent_key = ClientApiKeyId::new("parent").unwrap();
        let child_key = ClientApiKeyId::new("child").unwrap();
        let policies = [
            (&parent_key, "sk_parent", "parent-default", 3),
            (&child_key, "sk_child", "child-default", 9),
        ]
        .into_iter()
        .map(|(key, token, name, max_concurrency)| {
            ClientPolicy::new(
                key.clone(),
                PlaintextClientApiKey::new(token).unwrap(),
                Arc::new(
                    account_scope(&provider, "acct_start")
                        .as_ref()
                        .clone()
                        .with_fast_mode_override(Some(FastMode::Disabled))
                        .with_request_profiles(profiles(name)),
                ),
                true,
                RateLimits {
                    max_concurrency,
                    requests_per_minute: 10,
                },
            )
        })
        .collect();
        let snapshot = RuntimeSnapshot::new(
            ConfigRevision::new(1).unwrap(),
            gateway_core::settings::SettingsValues::new(1, "smart", Default::default(), None, None),
            vec![provider],
            vec![],
            policies,
        )
        .unwrap()
        .with_settings(original.settings())
        .unwrap();
        let snapshots = RuntimeSnapshotHandle::new(snapshot);
        let service = DefaultExecutionService::new(
            snapshots.clone(),
            Arc::new(TrackingExecutionStore::default()),
            ProviderRegistry::default(),
            Arc::new(UnusedAdmissions),
            Arc::new(UnusedContinuation),
            Arc::new(RecordingClientApiKeyUsage::default()),
            Arc::new(crate::RecordingDiagnostics::default()),
        );
        let parent = service
            .prepare_execution(service.authenticate("sk_parent").unwrap())
            .await
            .unwrap();
        let previous = parent.request_settings().execution_values().unwrap();
        let configuration = RequestSettings::new(snapshots.acquire().unwrap())
            .with_execution(parent.client().policy(), previous.timeout_ms);
        let mut values = previous.clone();
        values.fast_mode = Some(FastMode::Default);
        values.client_limits = RateLimits::unlimited();
        values.timeout_ms = Some(90_000);
        let mut runtime = serde_json::to_value(&values.runtime).unwrap();
        runtime["model_mappings"] = json!({"child-alias":"model"});
        values.runtime = serde_json::from_value(runtime).unwrap();
        let changed = configuration
            .replace_execution(&values, "settings-plugin")
            .unwrap();
        for (token, expected_limit, expected_fast, expected_timeout, profile) in [
            (
                "sk_parent",
                0,
                FastMode::Default,
                Some(90_000),
                "parent-default",
            ),
            ("sk_child", 9, FastMode::Disabled, None, "child-default"),
        ] {
            let request = ClientAuthenticationRequest::bearer(token)
                .unwrap()
                .with_settings(changed.clone());
            let client = service.authenticate_request(request).await.unwrap();
            let mut prepared = service.prepare_execution(client).await.unwrap();
            let settings = prepared.request_settings();
            let compiled = settings.snapshot();
            prepared.apply_settings(&settings).unwrap();
            assert!(Arc::ptr_eq(prepared.client().snapshot(), &compiled));
            let actual = prepared.request_settings().execution_values().unwrap();
            assert_eq!(
                prepared.request_settings().execution_values(),
                Some(actual.clone())
            );
            assert_eq!(actual.client_limits.max_concurrency, expected_limit);
            assert_eq!(actual.fast_mode, Some(expected_fast));
            assert_eq!(actual.timeout_ms, expected_timeout);
            let facts = serde_json::to_value(actual.runtime).unwrap();
            assert_eq!(facts["request_profiles"]["openai"]["identity"], profile);
            assert_eq!(facts["model_mappings"]["child-alias"], "model");
        }
        assert!(
            changed.inspect()["overrides"]
                .get("request_profiles")
                .is_none()
        );
        assert_eq!(
            changed.inspect()["execution"]["client_limits"]["value"]["max_concurrency"],
            0
        );
        assert!(
            configuration.inspect()["overrides"]
                .as_object()
                .unwrap()
                .is_empty()
        );
    });
}

#[test]
fn image_policy_stays_frozen_for_prepared_requests_and_refreshes_for_the_next_turn() {
    block_on(async {
        let snapshot = |revision, allowed| {
            start_snapshot_with_image_policy(
                revision,
                true,
                RateLimits::unlimited(),
                FastMode::Default,
                allowed,
            )
        };
        let snapshots = RuntimeSnapshotHandle::new(snapshot(1, false));
        let admissions = Arc::new(Admissions::default());
        let service = DefaultExecutionService::new(
            snapshots.clone(),
            Arc::new(TrackingExecutionStore::default()),
            ProviderRegistry::default(),
            admissions.clone(),
            Arc::new(UnusedContinuation),
            Arc::new(RecordingClientApiKeyUsage::default()),
            Arc::new(crate::RecordingDiagnostics::default()),
        );
        let client = service.authenticate("sk_start_test").unwrap();
        let prepared = service.prepare_execution(client.clone()).await.unwrap();
        // 关闭生图不影响文本请求的正常准入
        let text = service
            .start(request(&service, ClientTransport::HttpJson))
            .await
            .unwrap();
        text.session.detach_finalize().await;
        assert_eq!(admissions.limits.lock().unwrap().len(), 1);
        snapshots.publish(snapshot(2, true));
        assert!(
            !prepared
                .client()
                .policy()
                .account_scope()
                .permissions()
                .image_generation
        );
        let next = service.prepare_execution(client).await.unwrap();
        assert!(
            next.client()
                .policy()
                .account_scope()
                .permissions()
                .image_generation
        );
        let input = request(&service, ClientTransport::WebSocket);
        let operation = Operation::Generate(GenerateRequest::from_protocol_payload(
            ProtocolPayload::json_object(
                "openai",
                json!({"model":"gpt-start","tools":[{"type":"image_generation"}]})
                    .as_object()
                    .unwrap()
                    .clone(),
            )
            .unwrap(),
        ));
        let result = service
            .start_prepared(
                prepared,
                gateway_core::engine::execution::PreparedExecutionRequest {
                    public_model: input.public_model,
                    operation,
                    metadata: input.metadata,
                },
            )
            .await;
        assert!(matches!(result, Err(error) if error.kind() == GatewayErrorKind::PolicyDenied));
        assert_eq!(admissions.limits.lock().unwrap().len(), 1);
    });
}

#[test]
fn cancelled_prepared_execution_records_rejection_without_admission_or_model_request() {
    block_on(async {
        let store = Arc::new(TrackingExecutionStore::default());
        let service = DefaultExecutionService::new(
            RuntimeSnapshotHandle::new(start_snapshot()),
            store.clone(),
            ProviderRegistry::default(),
            Arc::new(UnusedAdmissions),
            Arc::new(UnusedContinuation),
            Arc::new(RecordingClientApiKeyUsage::default()),
            Arc::new(crate::RecordingDiagnostics::default()),
        );
        let request = request(&service, ClientTransport::HttpJson);
        let prepared = service.prepare_execution(request.client).await.unwrap();
        let id = prepared.request_id().clone();
        prepared.cancellation().cancel();
        let result = service
            .start_prepared(
                prepared,
                gateway_core::engine::execution::PreparedExecutionRequest {
                    public_model: request.public_model,
                    operation: request.operation,
                    metadata: request.metadata,
                },
            )
            .await;
        assert!(matches!(result, Err(error) if error.kind() == GatewayErrorKind::Cancelled));
        let rejected = store.entry_rejections.lock().unwrap();
        assert_eq!(rejected.len(), 1);
        assert!(
            matches!(&rejected[0], gateway_core::engine::EntryRejection::Operational { request_id, error, .. } if *request_id == id && error.kind() == GatewayErrorKind::Cancelled)
        );
        assert!(store.requests.lock().unwrap().is_empty());
    });
}

struct EofResponseTranslator {
    protocol: &'static str,
}

impl NativeResponseTranslator for EofResponseTranslator {
    fn source_protocol(&self) -> &str {
        "native-test"
    }
    fn target_protocol(&self) -> &str {
        "openai"
    }
    fn translate(
        &mut self,
        _: &ProtocolWireEvent,
    ) -> Result<Vec<ProtocolWireEvent>, ProviderError> {
        Ok(Vec::new())
    }
    fn finish(&mut self) -> Result<Vec<ProtocolWireEvent>, ProviderError> {
        Ok(vec![
            ProtocolWireEvent::json(
                self.protocol,
                None,
                json!({"type":"response.output_item.done"}),
            )
            .unwrap(),
            ProtocolWireEvent::json(self.protocol, None, json!({"type":"response.completed"}))
                .unwrap(),
        ])
    }
}

#[test]
fn eof_translation_preserves_terminal_facts_and_validates_output_protocol() {
    for protocol in ["openai", "foreign"] {
        let metadata = ProviderCallMetadata::new(
            ProviderKind::new("fixture").unwrap(),
            UpstreamModelId::new("model").unwrap(),
            ProviderAccountId::new("acct_fixture").unwrap(),
            UpstreamTransport::new("http").unwrap(),
        );
        let mut stream = ProviderStream::new(metadata, futures::stream::empty(), ())
            .with_native_response_translator(EofResponseTranslator { protocol });
        let result = stream.translate_native_response(
            ProviderEvent::canonical(GatewayEvent::Completed(ResponseMeta::new(
                "response", "model",
            ))),
            true,
        );
        if protocol == "foreign" {
            assert!(result.is_err());
            continue;
        }
        let events = result.unwrap();
        assert_eq!(events.len(), 2);
        assert!(events[0].canonical_facts().is_empty());
        assert!(matches!(
            events[1].canonical_facts(),
            [GatewayEvent::Completed(_)]
        ));
    }
}
