//! 验证 xAI 调度规则在租约争用、排队与原生续写时的实际效果

use super::*;
use futures::FutureExt;
use gateway_core::account::ProviderAccountId;
use gateway_core::concurrency::ConcurrencyQueuePolicy;
use gateway_core::engine::policy::{
    AccountScheduleDecision, AccountScheduleInput, AccountScheduleRule, ModelRouteDecision,
    ModelRouteInput, RequestPolicyContext, RequestPolicyFault, RequestPolicyPlan,
};

#[derive(Debug)]
struct SchedulingRules {
    rules: Vec<AccountScheduleRule>,
    seen: Arc<Mutex<Vec<AccountScheduleInput>>>,
}

fn scheduling_policy(
    id: &ModelRequestId,
    key: &ClientApiKeyId,
    rules: Vec<AccountScheduleRule>,
    seen: &Arc<Mutex<Vec<AccountScheduleInput>>>,
) -> RequestPolicyContext {
    RequestPolicyContext::new(
        Arc::new(SchedulingRules {
            rules,
            seen: seen.clone(),
        }),
        ExtensionSetReference::new(
            ExtensionSetId::new("filter-test".into()).unwrap(),
            Arc::new(TestExtensionLease),
        ),
        id.clone(),
        key.clone(),
        vec![],
    )
}

impl RequestPolicyPlan for SchedulingRules {
    fn route_model(
        &self,
        _: ModelRouteInput,
    ) -> BoxFuture<'static, Result<ModelRouteDecision, RequestPolicyFault>> {
        Box::pin(async { Ok(ModelRouteDecision::Unhandled) })
    }

    fn schedule_account(
        &self,
        input: AccountScheduleInput,
    ) -> BoxFuture<'static, Result<AccountScheduleDecision, RequestPolicyFault>> {
        let rules = self.rules.clone();
        self.seen.lock().unwrap().push(input);
        Box::pin(async move { Ok(AccountScheduleDecision::Delegate { rules }) })
    }
}

#[derive(Debug)]
struct DelayTwice(AtomicUsize);

impl RequestPolicyPlan for DelayTwice {
    fn route_model(
        &self,
        _: ModelRouteInput,
    ) -> BoxFuture<'static, Result<ModelRouteDecision, RequestPolicyFault>> {
        unreachable!("unused routing hook")
    }

    fn schedule_account(
        &self,
        input: AccountScheduleInput,
    ) -> BoxFuture<'static, Result<AccountScheduleDecision, RequestPolicyFault>> {
        if self.0.fetch_add(1, Ordering::SeqCst) >= 2 {
            return Box::pin(async { Ok(AccountScheduleDecision::Delegate { rules: vec![] }) });
        }
        let rules = input
            .candidates()
            .iter()
            .map(|candidate| AccountScheduleRule::Delay {
                account_id: candidate.account_id().clone(),
                delay_ms: NonZeroU32::new(30).unwrap(),
            })
            .collect();
        Box::pin(async move { Ok(AccountScheduleDecision::Delegate { rules }) })
    }
}

#[derive(Debug)]
struct PreferAdapterAccount(ProviderAccountId);

impl RequestPolicyPlan for PreferAdapterAccount {
    fn route_model(
        &self,
        _: ModelRouteInput,
    ) -> BoxFuture<'static, Result<ModelRouteDecision, RequestPolicyFault>> {
        Box::pin(async { Ok(ModelRouteDecision::Unhandled) })
    }

    fn schedule_account(
        &self,
        input: AccountScheduleInput,
    ) -> BoxFuture<'static, Result<AccountScheduleDecision, RequestPolicyFault>> {
        let preferred = self.0.clone();
        let decision = if input
            .candidates()
            .iter()
            .any(|candidate| candidate.account_id() == &preferred)
        {
            AccountScheduleDecision::Pick(preferred)
        } else {
            AccountScheduleDecision::Delegate { rules: vec![] }
        };
        Box::pin(async move { Ok(decision) })
    }
}

#[derive(Debug, Clone, Copy)]
enum AdapterState {
    Available,
    Unavailable,
    AuthenticationMismatch,
}

#[derive(Debug)]
struct AccountEligibilityPlan {
    state: AdapterState,
    polls: Arc<std::sync::atomic::AtomicUsize>,
}

impl gateway_core::engine::upstream_adapter::UpstreamAdapterPlan for AccountEligibilityPlan {
    fn select(
        &self,
        _: gateway_core::engine::ModelRouteScope<'_>,
        _: &ProviderKind,
        account: Option<&ProviderAccountId>,
    ) -> Result<UpstreamAdapterSelection, ProviderError> {
        let Some(account) = account else {
            return Ok(UpstreamAdapterSelection::PendingAccount);
        };
        if account != &account_id("adapter-filter-a") {
            return Ok(UpstreamAdapterSelection::Native);
        }
        match self.state {
            AdapterState::Unavailable => Err(ProviderError::new(
                ProviderErrorKind::Unavailable,
                UpstreamSendState::NotSent,
            )),
            AdapterState::Available | AdapterState::AuthenticationMismatch => Ok(
                UpstreamAdapterSelection::Adapter(Arc::new(AccountAdapter {
                    supports_authentication: matches!(self.state, AdapterState::Available),
                    polls: Arc::clone(&self.polls),
                })),
            ),
        }
    }
}

#[derive(Debug)]
struct AccountAdapter {
    supports_authentication: bool,
    polls: Arc<std::sync::atomic::AtomicUsize>,
}

impl gateway_core::engine::upstream_adapter::UpstreamAdapter for AccountAdapter {
    fn transport(&self) -> &str {
        "http_sse"
    }

    fn supports_authentication(&self, _: &str) -> bool {
        self.supports_authentication
    }

    fn execute(
        self: Arc<Self>,
        _: gateway_core::engine::upstream_adapter::UpstreamAdapterInvocation,
    ) -> gateway_core::engine::provider::EventStream {
        Box::pin(futures::stream::once(async move {
            self.polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(ProviderError::new(
                ProviderErrorKind::Cancelled,
                UpstreamSendState::NotSent,
            ))
        }))
    }
}

#[derive(Default)]
struct Leases {
    busy: Mutex<bool>,
    denied: Mutex<Option<ProviderAccountId>>,
    attempted: Mutex<Vec<ProviderAccountId>>,
}

impl ProviderLeasePort for Leases {
    fn load_state<'a>(
        &'a self,
        key: &'a ClientApiKeyId,
        provider: &'a ProviderKind,
        ids: &'a [ProviderAccountId],
        pool: gateway_core::provider_ports::ProviderConcurrencyPool,
    ) -> BoxFuture<'a, Result<ProviderSchedulingState, ProviderStoreError>> {
        Box::pin(async move {
            let state = DiagnosticLeasePort
                .load_state(key, provider, ids, pool)
                .await?;
            let mut signals = state.signals().clone();
            if *self.busy.lock().unwrap() {
                for signal in signals.values_mut() {
                    signal.in_flight = u32::MAX;
                }
            }
            Ok(ProviderSchedulingState::new(signals, 0))
        })
    }

    fn try_acquire(
        &self,
        request: ProviderLeaseRequest,
    ) -> BoxFuture<'_, Result<ProviderLeaseAcquisition, ProviderStoreError>> {
        Box::pin(async move {
            let ProviderLeaseRequest::Scheduling(request) = request else {
                panic!("scheduling lease")
            };
            self.attempted
                .lock()
                .unwrap()
                .push(request.account_id().clone());
            if self.denied.lock().unwrap().as_ref() == Some(request.account_id()) {
                Ok(ProviderLeaseAcquisition::Busy {
                    retry_after: Some(Duration::from_millis(10)),
                })
            } else {
                Ok(ProviderLeaseAcquisition::Acquired(Box::new(())))
            }
        })
    }
}

struct SchedulingFixture {
    provider: Arc<GrokBuildProvider>,
    scope: Arc<FrozenAccountScope>,
    store: Arc<MemoryProviderAccountStore>,
    cache: Arc<MemoryGrokCatalogCache>,
}

impl SchedulingFixture {
    async fn new(
        ids: &[&str],
        leases: Arc<Leases>,
        transport: Arc<StubInferenceTransport>,
    ) -> Self {
        let store = MemoryProviderAccountStore::shared();
        let repository = GrokCredentialRepository::new(store.clone());
        let mut accounts = BTreeMap::new();
        let kind = ProviderKind::new("xai").unwrap();
        for suffix in ids {
            let input = create_input(suffix, suffix);
            seed_input(&store, &input).await.unwrap();
            repository
                .update_state(&UpdateGrokCredentialState {
                    account_id: input.account_id.clone(),
                    expected_revision: CredentialRevision::new(1).unwrap(),
                    credential_state: CredentialState::Ready,
                    error_reason: None,
                    error_message: None,
                    observed_at: chrono::Utc::now(),
                })
                .await
                .unwrap();
            accounts.insert(
                input.account_id,
                RuntimeAccount::new(kind.clone(), BTreeSet::new()),
            );
        }
        let cache = MemoryGrokCatalogCache::shared();
        let selector = GrokAccountSessionSelector::new(
            kind.clone(),
            repository.clone(),
            cache.clone(),
            Arc::new(crate::support::grok_quota_service(
                repository.clone(),
                Arc::new(UnavailableBillingTransport),
            )),
            leases,
            Arc::new(MemoryCooldownPort::default()),
            Arc::new(AccountFeedbackStats::default()),
            Arc::new(crate::support::TestSessionAffinity::default()),
        );
        let provider = Arc::new(
            GrokBuildProvider::new(
                Arc::new(selector),
                transport,
                Arc::new(crate::support::grok_catalog_service(
                    repository,
                    Arc::new(StaticCatalogTransport),
                    cache.clone(),
                )),
                StubRecovery::new(GrokCredentialRecoveryOutcome::Unavailable),
                Arc::new(AccountFeedbackStats::default()),
                crate::support::xai_wire_profile(),
            )
            .unwrap(),
        );
        let scope = Arc::new(FrozenAccountScope::new(
            Arc::new(RuntimeAccountDirectory::new(accounts)),
            ClientRoutingScope::all_accounts(),
        ));
        Self {
            provider,
            scope,
            store,
            cache,
        }
    }

    fn request(&self, operation: Operation) -> ProviderRequest {
        let kind = ProviderKind::new("xai").unwrap();
        let snapshot = RuntimeSnapshot::new(
            ConfigRevision::new(1).unwrap(),
            gateway_core::settings::SettingsValues::new(2, "smart", Default::default(), None, None),
            vec![kind.clone()],
            vec![ProviderModel::new(
                kind,
                UpstreamModelId::new(MODEL).unwrap(),
                ModelCapabilities::new(BTreeSet::from([OperationKind::Generate]), Some(131_072))
                    .with_feature(Feature::NativeContinuation, SupportLevel::Native),
            )],
            vec![],
        )
        .unwrap();
        let plan = snapshot
            .plan(
                &PublicModelId::new(MODEL).unwrap(),
                &operation,
                self.scope.clone(),
                &RoutingContext::default(),
            )
            .unwrap();
        ProviderRequest::new(operation, plan.candidates()[0].clone())
    }
}

#[tokio::test]
async fn delayed_accounts_must_wait_again_when_the_scheduler_repeats_the_delay() {
    for max_waiting in [0, 1] {
        let leases = Arc::new(Leases::default());
        let transport = StubInferenceTransport::success();
        let fixture = SchedulingFixture::new(&["delay-a"], leases.clone(), transport.clone()).await;
        let id = ModelRequestId::new("req_xai_delay").unwrap();
        let key = ClientApiKeyId::new("key_xai_contract").unwrap();
        let scheduler = Arc::new(DelayTwice(AtomicUsize::new(0)));
        let policy = RequestPolicyContext::new(
            scheduler.clone(),
            ExtensionSetReference::new(
                ExtensionSetId::new("delay-test".into()).unwrap(),
                Arc::new(TestExtensionLease),
            ),
            id.clone(),
            key.clone(),
            vec![],
        );
        let attempt = AttemptContext::new(
            gateway_core::engine::RequestAttemptContext::new(id, key)
                .with_request_policy(Some(policy)),
            NonZeroU32::MIN,
            SystemTime::now() + Duration::from_secs(5),
            selection_policy().with_queue(ConcurrencyQueuePolicy {
                max_waiting,
                timeout: Duration::from_secs(2),
            }),
            AccountAttemptContext::new(BTreeSet::new(), None, None)
                .with_account_scope(fixture.scope.clone()),
            None,
            CancellationToken::new(),
        );
        let started = std::time::Instant::now();
        let mut pending = Box::pin(
            fixture
                .provider
                .clone()
                .execute(fixture.request(operation()), attempt),
        );
        if max_waiting == 0 {
            let error = pending.await.err().unwrap();
            assert_eq!(error.kind(), ProviderErrorKind::AccountCapacityUnavailable);
            assert_eq!(scheduler.0.load(Ordering::SeqCst), 1);
            assert_eq!(error.send_state(), UpstreamSendState::NotSent);
            assert!(leases.attempted.lock().unwrap().is_empty());
            assert_eq!(transport.calls.load(Ordering::SeqCst), 0);
        } else {
            assert!(pending.as_mut().now_or_never().is_none());
            assert!(leases.attempted.lock().unwrap().is_empty());
            assert_eq!(transport.calls.load(Ordering::SeqCst), 0);
            let stream = pending.await.unwrap();
            assert!(started.elapsed() >= Duration::from_millis(60));
            assert_eq!(
                stream.metadata().provider_account_id(),
                &account_id("delay-a")
            );
            assert_eq!(scheduler.0.load(Ordering::SeqCst), 3);
            assert_eq!(leases.attempted.lock().unwrap().len(), 1);
            assert!(stream.collect::<Vec<_>>().await.iter().all(Result::is_ok));
            assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
        }
    }
}

#[tokio::test]
async fn mixed_rules_only_attempt_the_remaining_account_and_recheck_after_contention() {
    for contend in [false, true] {
        let chosen = account_id("mixed-c");
        let leases = Arc::new(Leases {
            denied: Mutex::new(contend.then(|| chosen.clone())),
            ..Default::default()
        });
        let transport = StubInferenceTransport::success();
        let fixture = SchedulingFixture::new(
            &["mixed-a", "mixed-b", "mixed-c"],
            leases.clone(),
            transport.clone(),
        )
        .await;
        let id = ModelRequestId::new("req_xai_mixed").unwrap();
        let key = ClientApiKeyId::new("key_xai_contract").unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let rules = vec![
            AccountScheduleRule::Exclude {
                account_id: account_id("mixed-a"),
            },
            AccountScheduleRule::Delay {
                account_id: account_id("mixed-b"),
                delay_ms: NonZeroU32::new(250).unwrap(),
            },
        ];
        let policy = scheduling_policy(&id, &key, rules, &seen);
        let attempt = AttemptContext::new(
            gateway_core::engine::RequestAttemptContext::new(id, key)
                .with_request_policy(Some(policy)),
            NonZeroU32::MIN,
            SystemTime::now() + Duration::from_secs(5),
            selection_policy().with_queue(ConcurrencyQueuePolicy {
                max_waiting: 1,
                timeout: Duration::from_secs(2),
            }),
            AccountAttemptContext::new(BTreeSet::new(), None, None)
                .with_account_scope(fixture.scope.clone()),
            None,
            CancellationToken::new(),
        );
        let request = fixture.request(operation());
        let mut pending = Box::pin(fixture.provider.execute(request, attempt));
        if contend {
            assert!(pending.as_mut().now_or_never().is_none());
            assert_eq!(transport.calls.load(Ordering::SeqCst), 0);
            assert_eq!(
                leases.attempted.lock().unwrap().as_slice(),
                std::slice::from_ref(&chosen)
            );
            let observed = seen.lock().unwrap();
            let recheck = observed.last().unwrap().candidates();
            assert_eq!(recheck.len(), 3);
            assert!(recheck.iter().all(|candidate| candidate.available()
                == (candidate.account_id() == &account_id("mixed-a"))));
            *leases.denied.lock().unwrap() = None;
        }
        let stream = pending.await.unwrap();
        assert_eq!(stream.metadata().provider_account_id(), &chosen);
        let attempts = if contend { 2 } else { 1 };
        assert_eq!(*leases.attempted.lock().unwrap(), vec![chosen; attempts]);
        assert!(stream.collect::<Vec<_>>().await.iter().all(Result::is_ok));
        assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn filtered_scheduling_covers_lease_retry_waiting_and_pinned_terminal_rejection() {
    for mode in ["retry", "wait", "all", "pin"] {
        let leases = Arc::new(Leases {
            busy: Mutex::new(matches!(mode, "wait" | "all")),
            denied: Mutex::new((mode == "retry").then(|| account_id("filter-b"))),
            ..Default::default()
        });
        let transport = StubInferenceTransport::success();
        let fixture = SchedulingFixture::new(
            &["filter-a", "filter-b", "filter-c"],
            leases.clone(),
            transport.clone(),
        )
        .await;
        let id = ModelRequestId::new("req_xai_filter").unwrap();
        let key = ClientApiKeyId::new("key_xai_contract").unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let excluded = if mode == "all" {
            &["filter-a", "filter-b", "filter-c"][..]
        } else {
            &["filter-a"][..]
        };
        let rules = excluded
            .iter()
            .map(|id| AccountScheduleRule::Exclude {
                account_id: account_id(id),
            })
            .collect();
        let policy = scheduling_policy(&id, &key, rules, &seen);
        let continuation = (mode == "pin").then(|| {
            ContinuationBinding::Pinned(NativeContinuationPin::new(
                PreviousResponseId::new("client_response"),
                PreviousResponseId::new("upstream_response"),
                key.clone(),
                ProviderKind::new("xai").unwrap(),
                account_id("filter-a"),
            ))
        });
        let request = fixture.request(operation());
        let attempt = AttemptContext::new(
            gateway_core::engine::RequestAttemptContext::new(id, key)
                .with_request_policy(Some(policy)),
            NonZeroU32::MIN,
            SystemTime::now() + Duration::from_secs(5),
            selection_policy().with_queue(ConcurrencyQueuePolicy {
                max_waiting: 1,
                timeout: Duration::from_secs(2),
            }),
            AccountAttemptContext::new(BTreeSet::new(), None, None)
                .with_account_scope(fixture.scope.clone()),
            continuation,
            CancellationToken::new(),
        );
        let mut pending = Box::pin(fixture.provider.execute(request, attempt));
        if mode == "wait" {
            assert!(pending.as_mut().now_or_never().is_none());
            assert!(leases.attempted.lock().unwrap().is_empty());
            *leases.busy.lock().unwrap() = false;
        }
        let result = pending.await;
        if matches!(mode, "all" | "pin") {
            let error = result.err().expect("terminal filter rejection");
            assert_eq!(
                error.kind(),
                ProviderErrorKind::RequestPolicyDenied,
                "{mode}"
            );
            assert_eq!(error.send_state(), UpstreamSendState::NotSent);
            assert!(leases.attempted.lock().unwrap().is_empty());
            assert_eq!(transport.calls.load(Ordering::SeqCst), 0);
            if mode == "pin" {
                let seen = seen.lock().unwrap();
                let [owner] = seen[0].candidates() else {
                    panic!("native continuation must have one visible owner");
                };
                assert_eq!(owner.account_id(), &account_id("filter-a"));
                assert_eq!(
                    owner.role(),
                    gateway_core::engine::policy::AccountScheduleRole::Pinned
                );
                assert!(!owner.session_bound());
            }
        } else {
            let stream = result.expect("allowed account");
            assert_ne!(
                stream.metadata().provider_account_id(),
                &account_id("filter-a")
            );
            assert!(
                leases
                    .attempted
                    .lock()
                    .unwrap()
                    .iter()
                    .all(|id| id != &account_id("filter-a"))
            );
            if mode == "retry" {
                assert_eq!(
                    stream.metadata().provider_account_id(),
                    &account_id("filter-c")
                );
                assert!(
                    seen.lock()
                        .unwrap()
                        .iter()
                        .flat_map(|input| input.candidates())
                        .any(
                            |candidate| candidate.account_id() == &account_id("filter-b")
                                && !candidate.available()
                        )
                );
            }
        }
        assert!(
            fixture
                .store
                .account(&account_id("filter-a"))
                .unwrap()
                .enabled()
        );
    }
}

#[tokio::test]
async fn account_scoped_adapter_filters_candidates_by_adapter_and_native_request_eligibility() {
    for (state, prewarm) in [
        (AdapterState::Available, false),
        (AdapterState::Unavailable, false),
        (AdapterState::AuthenticationMismatch, false),
        (AdapterState::Available, true),
        (AdapterState::Unavailable, true),
        (AdapterState::AuthenticationMismatch, true),
    ] {
        let leases = Arc::new(Leases::default());
        let fixture = SchedulingFixture::new(
            &["adapter-filter-a", "adapter-filter-b"],
            leases.clone(),
            StubInferenceTransport::success(),
        )
        .await;
        if prewarm {
            let account = fixture
                .store
                .account(&account_id("adapter-filter-a"))
                .unwrap();
            let scope = provider_xai::GrokCatalogScope::for_account(&account).unwrap();
            let seed =
                provider_xai::GrokCredentialCatalogSeed::new(["grok-native-only"], None).unwrap();
            fixture
                .cache
                .replace(provider_xai::GrokPlanCatalog::new(
                    scope,
                    chrono::Utc::now(),
                    seed,
                ))
                .await
                .unwrap();
        }
        let id = ModelRequestId::new("req_xai_adapter_filter").unwrap();
        let key = ClientApiKeyId::new("key_xai_contract").unwrap();
        let policy = RequestPolicyContext::new(
            Arc::new(PreferAdapterAccount(account_id(
                if matches!(state, AdapterState::Available) {
                    "adapter-filter-b"
                } else {
                    "adapter-filter-a"
                },
            ))),
            ExtensionSetReference::new(
                ExtensionSetId::new("adapter-filter-policy".into()).unwrap(),
                Arc::new(TestExtensionLease),
            ),
            id.clone(),
            key.clone(),
            vec![],
        );
        let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let adapter_plan = gateway_core::engine::upstream_adapter::FrozenUpstreamAdapterPlan::new(
            Arc::new(AccountEligibilityPlan {
                state,
                polls: Arc::clone(&polls),
            }),
            ExtensionSetReference::new(
                ExtensionSetId::new("adapter-filter-plan".into()).unwrap(),
                Arc::new(TestExtensionLease),
            ),
        );
        let operation = if prewarm {
            Operation::Generate(GenerateRequest::from_protocol_payload(
                ProtocolPayload::json_object(
                    "openai",
                    object(json!({"model": MODEL, "input": "hello", "generate": false})),
                )
                .unwrap(),
            ))
        } else {
            operation()
        };
        let request = fixture.request(operation);
        let attempt = AttemptContext::new(
            gateway_core::engine::RequestAttemptContext::new(id, key)
                .with_request_policy(Some(policy))
                .with_upstream_adapters(Some(adapter_plan)),
            NonZeroU32::MIN,
            SystemTime::now() + Duration::from_secs(5),
            selection_policy(),
            AccountAttemptContext::new(BTreeSet::new(), None, None)
                .with_account_scope(fixture.scope.clone()),
            None,
            CancellationToken::new(),
        );

        let result = fixture.provider.execute(request, attempt).await;
        if prewarm && !matches!(state, AdapterState::Available) {
            assert_eq!(
                result
                    .err()
                    .expect("no adapter can accept the prewarm request")
                    .kind(),
                ProviderErrorKind::Unsupported
            );
            assert!(leases.attempted.lock().unwrap().is_empty());
            assert_eq!(polls.load(std::sync::atomic::Ordering::SeqCst), 0);
            continue;
        }
        let mut stream = result.expect("eligible account remains available");
        let selected_account = account_id(if prewarm {
            "adapter-filter-a"
        } else {
            "adapter-filter-b"
        });
        assert_eq!(
            stream.metadata().provider_account_id(),
            &selected_account,
            "{state:?}"
        );
        assert_eq!(polls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(
            leases
                .attempted
                .lock()
                .unwrap()
                .iter()
                .all(|account| account == &selected_account)
        );
        if prewarm {
            assert_eq!(
                stream.next().await.unwrap().unwrap_err().kind(),
                ProviderErrorKind::Cancelled
            );
            assert_eq!(polls.load(std::sync::atomic::Ordering::SeqCst), 1);
        }
        drop(stream);
    }
}

#[tokio::test]
async fn spillover_clears_tracing_for_both_affinity_sources_but_only_explicit_sessions_are_bound() {
    assert_spillover(Some("shared-session")).await;
    assert_spillover(None).await;
}

async fn assert_spillover(session: Option<&str>) {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let leases = Arc::new(Leases::default());
    let transport = StubInferenceTransport::sequence([
        InferenceMode::Success,
        InferenceMode::Success,
        InferenceMode::Success,
    ]);
    let fixture = SchedulingFixture::new(
        &["affinity-a", "affinity-b"],
        leases.clone(),
        transport.clone(),
    )
    .await;
    use gateway_core::account::AccountRelation::{Different, Same, Unknown};
    let observed = Arc::default();
    let plan = FrozenMiddlewarePlan::new(
        Arc::new(RecordingMiddleware {
            observed: Arc::clone(&observed),
            replacement: None,
            request_headers: vec![],
        }),
        ExtensionSetReference::new(
            ExtensionSetId::new("affinity-fixture".to_owned()).unwrap(),
            Arc::new(TestExtensionLease),
        ),
    );
    let mut primary = None;
    for (index, deny_primary) in [false, true, false].into_iter().enumerate() {
        *leases.denied.lock().unwrap() = if deny_primary { primary.clone() } else { None };
        let body = match session {
            Some(session) => {
                json!({"model":MODEL, "input":format!("turn {index}"), "prompt_cache_key":session})
            }
            None => json!({"model":MODEL, "input":"hello"}),
        };
        let operation = Operation::Generate(GenerateRequest::from_protocol_payload(
            ProtocolPayload::json_object("openai", object(body))
                .unwrap()
                .with_context(object(json!({"opaque_request_headers": [
                    ["traceparent", STANDARD.encode(b"trace")],
                    ["baggage", STANDARD.encode(b"account")],
                    ["x-compactions-remaining", STANDARD.encode(b"1")]
                ]}))),
        ));
        let id = ModelRequestId::new(format!("req_affinity_{index}")).unwrap();
        let key = ClientApiKeyId::new("key_xai_contract").unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let policy = scheduling_policy(&id, &key, vec![], &seen);
        let attempt = AttemptContext::new(
            gateway_core::engine::RequestAttemptContext::new(id, key)
                .with_request_policy(Some(policy))
                .with_middleware(
                    Some(plan.clone()),
                    Arc::from([]),
                    "/v1/responses".to_owned(),
                    ClientTransport::HttpSse,
                ),
            NonZeroU32::MIN,
            SystemTime::now() + Duration::from_secs(5),
            selection_policy()
                .with_account_affinity(gateway_core::account::AccountAffinity::Preferred),
            AccountAttemptContext::new(BTreeSet::new(), None, None)
                .with_account_scope(fixture.scope.clone()),
            None,
            CancellationToken::new(),
        );
        let stream = fixture
            .provider
            .clone()
            .execute(fixture.request(operation), attempt)
            .await
            .unwrap();
        let selected = stream.metadata().provider_account_id();
        let owner = primary.as_ref().filter(|_| session.is_some());
        let expected = if session.is_some() {
            [Unknown, Different, Same][index]
        } else {
            Unknown
        };
        assert_eq!(observed.lock().unwrap()[index].2, expected);
        for candidate in seen.lock().unwrap()[0].candidates() {
            assert_eq!(
                candidate.session_bound(),
                Some(candidate.account_id()) == owner
            );
        }
        assert_eq!(
            selected == primary.get_or_insert_with(|| selected.clone()),
            !deny_primary
        );
        assert!(stream.collect::<Vec<_>>().await.iter().all(Result::is_ok));
        let requests = transport.requests.lock().unwrap();
        let headers = requests[index].headers();
        for name in ["traceparent", "baggage"] {
            assert_eq!(
                headers.iter().any(|header| header.name() == name),
                !deny_primary
            );
        }
        assert!(
            headers
                .iter()
                .any(|header| header.name() == "x-compactions-remaining"
                    && header.value().as_ref() == b"1")
        );
    }
}
