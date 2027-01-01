//! 动态端点复用真实 Core 入口、冻结计划与计费会话

use super::*;
use gateway_core::metering::CalculatedCost;

const PATH: &str = "/v1/tasks/42";

#[derive(Default)]
struct TaskProvider {
    calls: AtomicUsize,
    fail_with_cost: bool,
}

#[async_trait]
impl Provider for TaskProvider {
    fn name(&self) -> &'static str {
        PLATFORM
    }

    fn catalog_generation(&self) -> ProviderCatalogGeneration {
        ProviderCatalogGeneration::default()
    }

    async fn query_model_capabilities(
        &self,
    ) -> Result<Vec<ProviderModelCapabilities>, ProviderError> {
        panic!("无模型端点不读取模型目录")
    }

    async fn execute(
        self: Arc<Self>,
        request: ProviderRequest,
        context: AttemptContext,
    ) -> Result<ProviderStream, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let Operation::ProviderHttp(http) = request.operation() else {
            panic!("应收到声明的端点请求");
        };
        let matched = http.matched_endpoint().unwrap();
        assert_eq!(matched.parameters["id"], "42");
        assert_eq!(matched.endpoint.operation, "task.cancel");
        assert_eq!(context.client_api_key_ref().as_str(), "key_start_test");
        let candidate = request.candidate();
        assert!(candidate.upstream_model().is_none());
        assert!(
            candidate
                .account_scope()
                .allowed_account_ids()
                .next()
                .is_none()
        );
        let metadata = ProviderCallMetadata::without_account(
            candidate.provider().clone(),
            None,
            UpstreamTransport::new("plugin").unwrap(),
        );
        let response = ResponseMeta::new("resp_task", "");
        let head = ProviderEvent::canonical(GatewayEvent::Started(response.clone()))
            .with_endpoint_head(202, Vec::new());
        let cost = ProviderEvent::canonical(GatewayEvent::CalculatedCost(
            CalculatedCost::from_usd_ticks(known_charge().scaled()).unwrap(),
        ));
        if self.fail_with_cost {
            let failure =
                ProviderError::new(ProviderErrorKind::Unavailable, UpstreamSendState::Ambiguous)
                    .with_atomic_client_events(vec![cost]);
            return Ok(ProviderStream::new(
                metadata,
                futures::stream::iter([Err(failure)]),
                (),
            ));
        }
        let completed = cost.with_fact(GatewayEvent::Completed(response));
        Ok(ProviderStream::new(
            metadata,
            futures::stream::iter([Ok(head), Ok(completed)]),
            (),
        ))
    }
}

fn tasks(index: &ExecutionExtensionIndex, provider: Arc<TaskProvider>) -> RuntimeSnapshot {
    let (id, plans) = registration(index, "tasks", Some(provider));
    let kind = ProviderKind::new(PLATFORM).unwrap();
    let endpoint = ProviderEndpoint {
        method: "DELETE".into(),
        path: "/v1/tasks/{id}".into(),
        operation: "task.cancel".into(),
        model: None,
        account: EndpointAccount::None,
        websocket: false,
    };
    let lease = Published {
        _plans: plans,
        endpoints: EndpointRegistry::new([(kind.clone(), endpoint)]).unwrap(),
        platform: ContributedProvider {
            owner: "example".into(),
            plugin_id: "plugin-example".into(),
            provider: kind,
            models: BTreeMap::new(),
        },
        model: None,
    };
    scoped_request_policy_snapshot(
        &[],
        Arc::new(RuntimeAccountDirectory::new(BTreeMap::new())),
        ClientRoutingScope::all_accounts(),
    )
    .with_extensions(Some(ExtensionSetReference::new(id, Arc::new(lease))))
}

fn call(
    service: &DefaultExecutionService,
    method: &str,
    path: &str,
    model: Option<&str>,
) -> StartProviderExecution {
    let StartExecution {
        client,
        mut metadata,
        ..
    } = request(service, ClientTransport::HttpJson);
    let matched = client
        .snapshot()
        .resolve_endpoint(method, path, false, model)
        .unwrap();
    metadata.protocol = "provider-http".into();
    metadata.endpoint = matched.endpoint.path.clone();
    let body = model.map_or_else(Bytes::new, |name| {
        Bytes::from(json!({"model":name}).to_string())
    });
    StartProviderExecution {
        client,
        provider: matched.provider.clone(),
        upstream_model: matched.upstream_model.clone(),
        operation: Operation::ProviderHttp(
            ProviderHttpRequest::for_endpoint(
                matched,
                None,
                Vec::new(),
                RawHttpPayload::new("provider-http", body).unwrap(),
            )
            .unwrap(),
        ),
        metadata,
    }
}

#[test]
fn accountless_endpoint_charges_the_authenticated_key_and_releases_admission_once() {
    block_on(async {
        let index = ExecutionExtensionIndex::default();
        let provider = Arc::new(TaskProvider::default());
        let snapshots = RuntimeSnapshotHandle::new(tasks(&index, provider.clone()));
        let admissions = Arc::new(Admissions::default());
        let budget = Arc::new(Budget {
            active: admissions.active.clone(),
            ..Default::default()
        });
        let store = Arc::new(TrackingExecutionStore::default());
        let service =
            execution_with_store(snapshots.clone(), index, admissions.clone(), store.clone())
                .with_budget(budget.clone());
        assert!(service.has_endpoint("DELETE", PATH, false));
        assert!(!service.has_endpoint("POST", PATH, false));
        assert!(!service.has_endpoint("DELETE", PATH, true));
        let mut started = service
            .start_provider_endpoint(call(&service, "DELETE", PATH, None))
            .await
            .unwrap();
        snapshots.publish(start_snapshot());
        assert!(!service.has_endpoint("DELETE", PATH, false));
        assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
        let head = started.session.next_event().await.unwrap().unwrap();
        assert_eq!(
            head.commit_requirement(),
            CommitRequirement::CommitBeforeDelivery
        );
        let events = head.into_provider_events();
        assert_eq!(events[0].endpoint_head().unwrap().0, 202);
        assert!(events[0].wire_event().is_none());
        started.session.commit_downstream(Some(202)).await.unwrap();
        assert!(started.session.next_event().await.unwrap().is_some());
        assert!(started.session.next_event().await.unwrap().is_none());
        assert!(started.session.is_finalized());
        let trace = started.session.trace().snapshot().unwrap();
        let events = trace["events"].as_array().unwrap();
        assert!(
            events
                .iter()
                .any(|event| event["stage"] == "upstream.selected"
                    && event["attemptIndex"] == 1
                    && event["data"]["provider"] == PLATFORM
                    && event["data"]["transport"] == "plugin")
        );
        assert!(
            events
                .iter()
                .all(|event| event["stage"] != "account.selected")
        );
        started.session.detach_finalize().await;
        assert_cleanup_completed(&admissions, &budget, &started.request_id);
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
        assert_eq!(store.requested_models(), [None]);
        assert_eq!(store.upstream_models(), [None]);
        assert_identity(&store, "task.cancel");
        assert!(
            store.attempts.lock().unwrap()[0]
                .provider_account_ref
                .is_none()
        );
    });
}

#[test]
fn endpoint_failure_with_only_a_charge_never_stages_an_empty_success() {
    block_on(async {
        let index = ExecutionExtensionIndex::default();
        let provider = Arc::new(TaskProvider {
            fail_with_cost: true,
            ..Default::default()
        });
        let snapshots = RuntimeSnapshotHandle::new(tasks(&index, provider.clone()));
        let admissions = Arc::new(Admissions::default());
        let budget = Arc::new(Budget {
            active: admissions.active.clone(),
            ..Default::default()
        });
        let service = execution(snapshots, index, admissions.clone()).with_budget(budget.clone());
        let mut started = service
            .start_provider_endpoint(call(&service, "DELETE", PATH, None))
            .await
            .unwrap();
        assert!(matches!(
            started.session.next_event().await,
            Err(EngineError::Provider(error)) if error.kind() == ProviderErrorKind::Unavailable
        ));
        assert!(started.session.is_finalized());
        started.session.detach_finalize().await;
        assert_cleanup_completed(&admissions, &budget, &started.request_id);
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    });
}

#[test]
fn accountless_endpoint_still_obeys_budget_and_pre_dispatch_cancellation() {
    block_on(async {
        for reject in [true, false] {
            let index = ExecutionExtensionIndex::default();
            let provider = Arc::new(TaskProvider::default());
            let snapshots = RuntimeSnapshotHandle::new(tasks(&index, provider.clone()));
            let admissions = Arc::new(Admissions::default());
            let budget = Arc::new(Budget {
                reject,
                active: admissions.active.clone(),
                ..Default::default()
            });
            let service =
                execution(snapshots, index, admissions.clone()).with_budget(budget.clone());
            let result = service
                .start_provider_endpoint(call(&service, "DELETE", PATH, None))
                .await;
            if reject {
                assert!(
                    matches!(result, Err(error) if error.kind() == GatewayErrorKind::BudgetExhausted)
                );
                assert!(budget.charges.lock().unwrap().is_empty());
            } else {
                result.unwrap().session.detach_finalize().await;
                let charges = budget.charges.lock().unwrap();
                assert_eq!(charges.len(), 1);
                assert_eq!(charges[0].amount_usd, Decimal::ZERO);
            }
            assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
            assert_eq!(admissions.releases.load(Ordering::SeqCst), 1);
            assert!(!admissions.active.load(Ordering::SeqCst));
        }
    });
}

#[test]
fn scheduled_endpoint_keeps_the_alias_and_never_replays_even_a_replay_safe_failure() {
    block_on(async {
        let index = ExecutionExtensionIndex::default();
        let provider = Arc::new(Executor {
            replay_first: true,
            ..Default::default()
        });
        let snapshots =
            RuntimeSnapshotHandle::new(published(&index, "chat-v1", Some(provider.clone())));
        let admissions = Arc::new(Admissions::default());
        let store = Arc::new(TrackingExecutionStore::default());
        let service = execution_with_store(
            snapshots.clone(),
            index.clone(),
            admissions.clone(),
            store.clone(),
        )
        .with_budget(super::super::journal::limited_budget(&admissions));
        let input = call(&service, "POST", "/v1/render", Some("alias"));
        let stale = call(&service, "POST", "/v1/render", Some("alias"));
        let prepared = service.prepare_execution(input.client).await.unwrap();
        let replacement = Arc::new(Executor::default());
        snapshots.publish(published(&index, "chat-v2", Some(replacement.clone())));
        assert!(service.start_provider_endpoint(stale).await.is_err());
        assert!(admissions.limits.lock().unwrap().is_empty());
        let mut started = service
            .start_prepared_provider_endpoint(
                prepared,
                input.provider,
                input.upstream_model,
                input.operation,
                input.metadata,
            )
            .await
            .unwrap();
        assert!(matches!(started.session.next_event().await,
            Err(EngineError::Provider(error)) if error.kind() == ProviderErrorKind::Transport
                && error.retry_is_prohibited()));
        assert!(started.session.is_finalized());
        assert_eq!(store.requested_models(), [Some("alias".into())]);
        assert_eq!(store.upstream_models(), [Some("chat-v1".into())]);
        assert_identity(&store, "render");
        assert_eq!(
            *provider.attempts.lock().unwrap(),
            [("chat-v1".into(), true)]
        );
        assert!(replacement.attempts.lock().unwrap().is_empty());
        assert_eq!(admissions.releases.load(Ordering::SeqCst), 1);
    });
}
