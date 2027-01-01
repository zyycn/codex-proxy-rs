//! 插件平台从目录、策略、观测到实际尝试均使用请求冻结的执行器

mod endpoints;

use super::*;
use gateway_core::routing::{
    ContributedProvider, EndpointAccount, EndpointRegistry, ProviderEndpoint, ProviderOrigin,
};

const PLATFORM: &str = "p-example";
const MODEL: &str = "p-example/chat";

fn assert_identity(store: &TrackingExecutionStore, operation: &str) {
    let attempts = store.attempts.lock().unwrap();
    assert_eq!(attempts.len(), 1);
    let attempt = &attempts[0];
    assert_eq!(attempt.provider_kind.as_str(), PLATFORM);
    assert_eq!(attempt.provider_operation.as_deref(), Some(operation));
    assert_eq!(
        attempt.provider_origin,
        ProviderOrigin::Plugin {
            instance_id: "example".into(),
            plugin_id: "plugin-example".into(),
        }
    );
    let finalizations = store.finalizations.lock().unwrap();
    assert_eq!(finalizations.len(), 1);
    let identity = finalizations[0].provider.as_ref().unwrap();
    assert_eq!(identity.kind, attempt.provider_kind);
    assert_eq!(identity.origin, attempt.provider_origin);
    assert_eq!(identity.operation, attempt.provider_operation);
}

struct Published {
    _plans: Arc<ExecutionExtensionPlans>,
    platform: ContributedProvider,
    model: Option<ContributedModel>,
    endpoints: EndpointRegistry,
}

impl ExtensionSetLease for Published {
    fn is_ready(&self) -> bool {
        true
    }

    fn providers(&self) -> &[ContributedProvider] {
        std::slice::from_ref(&self.platform)
    }

    fn models(&self) -> &[ContributedModel] {
        self.model.as_slice()
    }

    fn endpoints(&self) -> Option<&EndpointRegistry> {
        Some(&self.endpoints)
    }
}

#[derive(Default)]
struct Executor {
    replay_first: bool,
    observed: AtomicUsize,
    attempts: Mutex<Vec<(String, bool)>>,
}

#[async_trait]
impl Provider for Executor {
    fn name(&self) -> &'static str {
        PLATFORM
    }

    fn catalog_generation(&self) -> ProviderCatalogGeneration {
        ProviderCatalogGeneration::default()
    }

    fn request_observation(&self, _: &Operation, _: &ClientApiKeyId) -> ProviderRequestObservation {
        self.observed.fetch_add(1, Ordering::SeqCst);
        let mut observation = ProviderRequestObservation::default();
        observation.continuation.turn_hash = Some("fixture-turn".into());
        observation
    }

    async fn query_model_capabilities(
        &self,
    ) -> Result<Vec<ProviderModelCapabilities>, ProviderError> {
        panic!("目录只能使用已发布的贡献")
    }

    async fn execute(
        self: Arc<Self>,
        request: ProviderRequest,
        context: AttemptContext,
    ) -> Result<ProviderStream, ProviderError> {
        context
            .extension_scope()
            .trace()
            .record("fixture.provider", Value::Null);
        let candidate = request.candidate();
        let upstream = candidate.upstream_model().unwrap();
        let mut calls = self.attempts.lock().unwrap();
        calls.push((upstream.as_str().to_owned(), context.requires_pricing()));
        let error = ProviderError::new(ProviderErrorKind::Transport, UpstreamSendState::NotSent)
            .with_replay_safe();
        let error = if self.replay_first && calls.len() == 1 {
            // 同账号传输回退有独立预算，可暴露仅限制路由尝试次数的错误实现。
            match request.operation() {
                Operation::ProviderHttp(_) => error.with_pre_delivery_transport_fallback(),
                _ => error,
            }
        } else {
            error.with_retry_prohibited()
        };
        let account = ProviderAccountId::new("acct_plugin").unwrap();
        assert!(candidate.account_scope().allows(&account));
        Ok(ProviderStream::new(
            ProviderCallMetadata::new(
                candidate.provider().clone(),
                upstream.clone(),
                account,
                UpstreamTransport::new("http").unwrap(),
            ),
            futures::stream::iter([Err(error)]),
            (),
        ))
    }
}

fn registration(
    index: &ExecutionExtensionIndex,
    generation: &str,
    executor: Option<Arc<dyn Provider>>,
) -> (ExtensionSetId, Arc<ExecutionExtensionPlans>) {
    let id = ExtensionSetId::new(generation.to_owned()).unwrap();
    let providers = ProviderRegistry::new(executor).unwrap();
    let plans = index
        .register(
            id.clone(),
            Arc::new(ExecutionExtensionPlans {
                providers,
                ..Default::default()
            }),
        )
        .unwrap();
    (id, plans)
}

fn published(
    index: &ExecutionExtensionIndex,
    upstream: &str,
    executor: Option<Arc<Executor>>,
) -> RuntimeSnapshot {
    published_by(index, "example", upstream, executor, |_| {})
}

fn published_by(
    index: &ExecutionExtensionIndex,
    instance: &str,
    upstream: &str,
    executor: Option<Arc<Executor>>,
    configure: impl FnOnce(&mut ContributedModel),
) -> RuntimeSnapshot {
    let (id, plans) = registration(index, upstream, executor.map(|e| e as Arc<dyn Provider>));
    let native = ProviderKind::new("openai").unwrap();
    let plugin = ProviderKind::new(PLATFORM).unwrap();
    let account = ProviderAccountId::new("acct_plugin").unwrap();
    let group = AccountGroupId::new("grp_11111111111111111111111111111111").unwrap();
    let directory = RuntimeAccountDirectory::new(
        [
            (
                account.clone(),
                RuntimeAccount::new(plugin.clone(), [group.clone()].into()),
            ),
            (
                ProviderAccountId::new("acct_start").unwrap(),
                RuntimeAccount::new(native.clone(), [group.clone()].into()),
            ),
        ]
        .into(),
    );
    let scope = ClientRoutingScope::restricted(
        vec![RoutingGroupSnapshot::new(group.clone(), "Group".to_owned())],
        [group].into(),
        [native.clone(), plugin.clone()].into(),
    )
    .unwrap();
    let snapshot = scoped_request_policy_snapshot(&[native], Arc::new(directory), scope);
    let settings = snapshot
        .settings()
        .clone()
        .with_model_mappings([("alias".to_owned(), MODEL.to_owned())].into());
    let mut model = ContributedModel {
        owner: instance.into(),
        protocol: "openai".into(),
        id: PublicModelId::new(MODEL).unwrap(),
        provider: plugin.clone(),
        accounts: Arc::new([account].into()),
        capabilities: ModelCapabilities::new([OperationKind::Generate].into(), None)
            .with_endpoint_operations(["render".into()]),
        presentation: Default::default(),
    };
    configure(&mut model);
    let platform = ContributedProvider {
        owner: model.owner.clone(),
        plugin_id: "plugin-example".into(),
        provider: plugin,
        models: [(model.id.clone(), UpstreamModelId::new(upstream).unwrap())].into(),
    };
    snapshot
        .with_settings(&settings)
        .unwrap()
        .with_extensions(Some(ExtensionSetReference::new(
            id,
            Arc::new(Published {
                _plans: plans,
                endpoints: EndpointRegistry::new([(
                    platform.provider.clone(),
                    ProviderEndpoint {
                        method: "POST".into(),
                        path: "/v1/render".into(),
                        operation: "render".into(),
                        model: Some("$model".into()),
                        account: EndpointAccount::Schedule,
                        websocket: false,
                    },
                )])
                .unwrap(),
                platform,
                model: Some(model),
            }),
        )))
}

fn execution(
    snapshots: RuntimeSnapshotHandle,
    index: ExecutionExtensionIndex,
    admissions: Arc<Admissions>,
) -> DefaultExecutionService {
    execution_with_store(snapshots, index, admissions, Arc::default())
}

fn execution_with_store(
    snapshots: RuntimeSnapshotHandle,
    index: ExecutionExtensionIndex,
    admissions: Arc<Admissions>,
    store: Arc<TrackingExecutionStore>,
) -> DefaultExecutionService {
    DefaultExecutionService::new(
        snapshots,
        store,
        ProviderRegistry::new([
            Arc::new(CatalogProvider::Generic) as Arc<dyn Provider>,
            // 固定表即使存在同名执行器也不能接管请求
            Arc::new(Executor::default()),
        ])
        .unwrap(),
        admissions,
        Arc::new(UnusedContinuation),
        Arc::new(RecordingClientApiKeyUsage::default()),
        Arc::new(crate::RecordingDiagnostics::default()),
    )
    .with_execution_extensions(index)
}

#[test]
fn prepared_request_keeps_its_executor_and_model_across_publication_and_does_not_replay_faults() {
    block_on(async {
        let index = ExecutionExtensionIndex::default();
        let old = Arc::new(Executor::default());
        let new = Arc::new(Executor::default());
        let handle = RuntimeSnapshotHandle::new(published(&index, "chat-v1", Some(old.clone())));
        let admissions = Arc::new(Admissions::default());
        let store = Arc::new(TrackingExecutionStore::default());
        let service = execution_with_store(
            handle.clone(),
            index.clone(),
            admissions.clone(),
            store.clone(),
        );
        let mut input = request(&service, ClientTransport::HttpJson);
        let prepared = service
            .prepare_execution(input.client.clone())
            .await
            .unwrap()
            .with_extension_scope(
                plugin_origin_scope()
                    .with_trace(gateway_core::diagnostics::TraceContext::new("parent")),
            );
        let context = prepared.middleware_context(
            gateway_core::engine::middleware::MiddlewareTarget {
                request_id: prepared.request_id().clone(),
                mount: gateway_core::engine::middleware::MiddlewareMount::Request,
                attempt_index: None,
                operation: Some(input.operation.kind()),
                endpoint: input.metadata.endpoint.clone(),
                transport: input.metadata.transport,
                provider: None,
                model: Some(MODEL.into()),
                account_id: None,
            },
            prepared.extension_scope(),
        );
        let scope = context.extension_scope();
        scope.trace().record("fixture.request", Value::Null);
        handle.publish(published_by(
            &index,
            "replacement",
            "chat-v2",
            Some(new.clone()),
            |_| {},
        ));
        let mut started = service
            .start_prepared(
                prepared,
                gateway_core::engine::execution::PreparedExecutionRequest {
                    public_model: PublicModelId::new("alias").unwrap(),
                    operation: input.operation.clone(),
                    metadata: input.metadata.clone(),
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(started.session.next_event().await, Err(EngineError::Provider(error)) if error.retry_is_prohibited())
        );
        assert_eq!(old.observed.load(Ordering::SeqCst), 1);
        assert_eq!(
            *old.attempts.lock().unwrap(),
            [("chat-v1".to_owned(), false)]
        );
        assert_eq!(new.observed.load(Ordering::SeqCst), 0);
        assert_identity(&store, "generate");
        let trace: Value = serde_json::from_str(
            store.finalizations.lock().unwrap()[0]
                .diagnostic_trace_json
                .as_deref()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(trace, scope.trace().snapshot().unwrap());
        assert_eq!(trace["requestId"], started.request_id.as_str());
        assert_eq!(trace["turnHash"], "fixture-turn");
        assert_eq!(trace["events"][0]["stage"], "fixture.request");
        assert!(
            trace["events"]
                .as_array()
                .unwrap()
                .iter()
                .any(|event| event["stage"] == "account.selected"
                    && event["data"]["provider"] == PLATFORM
                    && event["data"]["accountId"] == "acct_plugin")
        );
        let service = service.with_budget(super::journal::limited_budget(&admissions));
        input.public_model = PublicModelId::new(MODEL).unwrap();
        let mut started = service.start(input).await.unwrap();
        assert!(
            matches!(started.session.next_event().await, Err(EngineError::Provider(error)) if error.retry_is_prohibited())
        );
        assert_eq!(new.observed.load(Ordering::SeqCst), 1);
        assert_eq!(
            *new.attempts.lock().unwrap(),
            [("chat-v2".to_owned(), true)]
        );
        let replacement = ProviderOrigin::Plugin {
            instance_id: "replacement".into(),
            plugin_id: "plugin-example".into(),
        };
        assert_eq!(
            store.attempts.lock().unwrap()[1].provider_origin,
            replacement
        );
        assert_eq!(
            store.finalizations.lock().unwrap()[1]
                .provider
                .as_ref()
                .unwrap()
                .origin,
            replacement
        );
    });
}

#[test]
fn withdrawing_a_platform_keeps_only_the_active_session_on_the_old_registry() {
    block_on(async {
        let index = ExecutionExtensionIndex::default();
        let executor = Arc::new(Executor::default());
        let retired = Arc::downgrade(&executor);
        let handle = RuntimeSnapshotHandle::new(published(&index, "chat-v1", Some(executor)));
        let service = execution(handle.clone(), index, Arc::default());
        let mut input = request(&service, ClientTransport::HttpJson);
        input.public_model = PublicModelId::new(MODEL).unwrap();
        let mut active = service.start(input).await.unwrap();
        assert!(service.has_endpoint("POST", "/v1/render", false));

        handle.publish(start_snapshot());
        assert!(!service.has_endpoint("POST", "/v1/render", false));
        let mut next = request(&service, ClientTransport::HttpJson);
        next.public_model = PublicModelId::new(MODEL).unwrap();
        assert!(!service.contains_public_model(&next.client, &next.public_model));
        assert!(service.start(next).await.is_err());
        assert!(matches!(active.session.next_event().await,
            Err(EngineError::Provider(error)) if error.retry_is_prohibited()));
        assert_eq!(
            *retired.upgrade().unwrap().attempts.lock().unwrap(),
            [("chat-v1".to_owned(), false)]
        );
        drop(active);
        assert!(retired.upgrade().is_none());
    });
}

#[test]
fn allowed_retry_stays_on_the_same_platform_and_publication() {
    block_on(async {
        let index = ExecutionExtensionIndex::default();
        let old = Arc::new(Executor {
            replay_first: true,
            ..Default::default()
        });
        let new = Arc::new(Executor::default());
        let handle = RuntimeSnapshotHandle::new(published(&index, "chat-v1", Some(old.clone())));
        let service = execution(handle.clone(), index.clone(), Arc::default());
        let mut input = request(&service, ClientTransport::HttpJson);
        input.public_model = PublicModelId::new(MODEL).unwrap();
        let mut started = service.start(input).await.unwrap();
        handle.publish(published(&index, "chat-v2", Some(new.clone())));
        assert!(matches!(started.session.next_event().await,
            Err(EngineError::Provider(error)) if error.retry_is_prohibited()));
        assert_eq!(
            *old.attempts.lock().unwrap(),
            [("chat-v1".to_owned(), false), ("chat-v1".to_owned(), false)]
        );
        assert!(new.attempts.lock().unwrap().is_empty());
        let trace = started.session.trace().snapshot().unwrap();
        let attempts: Vec<_> = trace["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|event| event["stage"] == "fixture.provider")
            .map(|event| event["attemptIndex"].as_u64().unwrap())
            .collect();
        assert_eq!(attempts, [1, 2]);
    });
}

#[test]
fn missing_execution_plan_never_uses_the_static_provider_for_a_qualified_request() {
    block_on(async {
        let published_index = ExecutionExtensionIndex::default();
        let snapshot = published(&published_index, "chat-v1", Some(Arc::default()));
        let generation = snapshot.extensions().unwrap();
        let kind = ProviderKind::new(PLATFORM).unwrap();
        assert!(published_index.provider(generation, &kind).is_some());
        let absent = ExecutionExtensionIndex::default();
        assert!(absent.provider(generation, &kind).is_none());
        let admissions = Arc::new(Admissions::default());
        let service = execution(
            RuntimeSnapshotHandle::new(snapshot),
            absent,
            admissions.clone(),
        );
        for name in [MODEL, "alias"] {
            let mut input = request(&service, ClientTransport::HttpJson);
            input.public_model = PublicModelId::new(name).unwrap();
            assert!(matches!(service.start(input).await,
                Err(error) if error.kind() == GatewayErrorKind::NoAvailableProvider));
        }
        assert!(admissions.limits.lock().unwrap().is_empty());
    });
}

#[test]
fn router_can_target_an_authorized_platform_by_model_or_explicit_provider() {
    block_on(async {
        for provider in [None, Some(ProviderKind::new(PLATFORM).unwrap())] {
            let index = ExecutionExtensionIndex::default();
            let executor = Arc::new(Executor::default());
            let snapshot = published(&index, "chat-v1", Some(executor.clone()));
            let policies = RequestPolicyExtensionIndex::default();
            let policy = Arc::new(FixedRoutingPolicy {
                decision: Ok(ModelRouteDecision::Route {
                    provider,
                    model: Some(PublicModelId::new(MODEL).unwrap()),
                }),
                inputs: Mutex::default(),
            });
            let _owner = policies
                .register(snapshot.extensions().unwrap().id().clone(), policy.clone())
                .unwrap();
            let service = execution(RuntimeSnapshotHandle::new(snapshot), index, Arc::default())
                .with_request_policies(policies);
            let mut started = service
                .start(request(&service, ClientTransport::HttpJson))
                .await
                .unwrap();
            assert!(matches!(started.session.next_event().await,
            Err(EngineError::Provider(error)) if error.retry_is_prohibited()));
            assert_eq!(
                policy.inputs.lock().unwrap()[0].available_providers(),
                &[
                    ProviderKind::new("openai").unwrap(),
                    ProviderKind::new(PLATFORM).unwrap()
                ]
                .into()
            );
            assert_eq!(
                *executor.attempts.lock().unwrap(),
                [("chat-v1".to_owned(), false)]
            );
        }
    });
}

#[test]
fn protocol_catalog_and_generation_agree_without_hiding_custom_endpoint_models() {
    block_on(async {
        use ModelCatalogFilter::{Generation, Protocol};
        for (filter, operation, listed) in [
            (Generation("anthropic"), Some(OperationKind::Generate), true),
            (Generation("anthropic"), None, false),
            (Generation("openai"), None, false),
            (Protocol("openai"), None, true),
            (Protocol("genai"), Some(OperationKind::CountTokens), true),
            (Protocol("vendor"), None, true),
            (Generation("vendor"), None, false),
        ] {
            let protocol = filter.protocol();
            let index = ExecutionExtensionIndex::default();
            let snapshot = published_by(
                &index,
                "example",
                "chat-v1",
                Some(Arc::default()),
                |model| {
                    model.protocol = protocol.into();
                    model.capabilities =
                        ModelCapabilities::new(operation.into_iter().collect(), None)
                            .with_endpoint_operations(["render".into()]);
                },
            );
            let service = execution(RuntimeSnapshotHandle::new(snapshot), index, Arc::default());
            let client = service
                .authenticate("sk_start_test")
                .unwrap()
                .with_provider_denial(Some((
                    ProviderKind::new("openai").unwrap(),
                    GatewayError::new(GatewayErrorKind::PolicyDenied, "Native provider denied"),
                )));
            let catalog = service
                .client_model_catalog(&client, filter, "", None)
                .await
                .unwrap()
                .into_iter()
                .map(gateway_core::routing::PublicModelDescriptor::into_model)
                .collect::<Vec<_>>();
            let all = service.public_models(&client);
            let generate = Operation::Generate(GenerateRequest::from_protocol_payload(
                ProtocolPayload::json_object(protocol, Default::default()).unwrap(),
            ));
            let view = client.snapshot();
            let scope = client.catalog_scope();
            let generated = view.public_models_for_operation(&scope, &generate);
            for name in ["alias", MODEL] {
                let id = PublicModelId::new(name).unwrap();
                assert_eq!(catalog.contains(&id), listed, "{protocol} {name}");
                assert_eq!(
                    generated.contains(&id),
                    operation == Some(OperationKind::Generate)
                );
                assert!(all.contains(&id));
                assert!(
                    view.resolve_endpoint("POST", "/v1/render", false, Some(name))
                        .is_ok()
                );
            }
        }
    });
}

#[test]
fn catalog_and_routing_reject_missing_executor_and_cross_platform_rewrites() {
    block_on(async {
        for enabled in [true, false] {
            let index = ExecutionExtensionIndex::default();
            let executor = Arc::new(Executor::default());
            let snapshot = published(&index, "chat-v1", enabled.then(|| executor.clone()));
            let policy_index = RequestPolicyExtensionIndex::default();
            let policy = Arc::new(FixedRoutingPolicy {
                decision: Ok(ModelRouteDecision::Route {
                    provider: None,
                    model: Some(PublicModelId::new("gpt-start").unwrap()),
                }),
                inputs: Mutex::default(),
            });
            let _owner = policy_index
                .register(snapshot.extensions().unwrap().id().clone(), policy.clone())
                .unwrap();
            let admissions = Arc::new(Admissions::default());
            let service = execution(
                RuntimeSnapshotHandle::new(snapshot),
                index,
                admissions.clone(),
            )
            .with_request_policies(policy_index);
            let client = service.authenticate("sk_start_test").unwrap();
            let models = service.public_models(&client);
            let catalog = service
                .client_model_catalog(
                    &client,
                    ModelCatalogFilter::Generation("openai"),
                    "0.154.0",
                    None,
                )
                .await
                .unwrap()
                .into_iter()
                .map(gateway_core::routing::PublicModelDescriptor::into_model)
                .collect::<Vec<_>>();
            for (name, expected) in [
                ("gpt-start", true),
                ("alias", enabled),
                (MODEL, enabled),
                ("p-missing/chat", false),
            ] {
                let model = PublicModelId::new(name).unwrap();
                assert_eq!(models.contains(&model), expected, "{name} in {models:?}");
                assert_eq!(catalog.contains(&model), expected, "{name} in {catalog:?}");
                assert_eq!(service.contains_public_model(&client, &model), expected);
                if name == "gpt-start" {
                    continue;
                }
                let mut input = request(&service, ClientTransport::HttpJson);
                input.public_model = model;
                assert!(service.start(input).await.is_err());
                assert!(!admissions.active.load(Ordering::SeqCst));
            }
            let inputs = policy.inputs.lock().unwrap();
            assert_eq!(inputs.len(), if enabled { 2 } else { 0 });
            for input in inputs.iter() {
                assert_eq!(
                    input.available_providers(),
                    &[ProviderKind::new(PLATFORM).unwrap()].into()
                );
            }
            assert_eq!(executor.observed.load(Ordering::SeqCst), 0);
        }
    });
}
