//! 验证 xAI 选号边界、账号容量与失败冷却反馈

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use chrono::Utc;
use gateway_core::account::{
    AccountAttemptFeedback, AccountConcurrencyLimit, AccountFeedbackStats, AccountRuntimeSignals,
    AccountSelectionPolicy, AccountWeight, CredentialCasOutcome, CredentialRevision,
    CredentialState, OpaqueProviderData, ProviderAccountId, ProviderAccountStore,
    ProviderAccountUpdate, QuotaAccessState, QuotaObservation, QuotaState, QuotaWriteOutcome,
    RotationStrategy,
};
use gateway_core::policy::ClientApiKeyId;
use gateway_core::provider_ports::{
    ProviderCooldownScope, ProviderLeaseAcquisition, ProviderLeasePort, ProviderLeaseRequest,
    ProviderSchedulingLeaseRequest, ProviderSchedulingState, ProviderStoreError,
};
use gateway_core::routing::{
    ClientRoutingScope, FrozenAccountScope, RuntimeAccount, RuntimeAccountDirectory,
    UpstreamModelId,
};
use provider_xai::{
    GrokAccountSessionSelector, GrokBillingRequest, GrokBillingTransport,
    GrokBillingTransportError, GrokBillingTransportErrorKind, GrokBillingTransportFuture,
    GrokCatalogScope, GrokCredentialAdmin, GrokCredentialCatalogCache, GrokCredentialCatalogSeed,
    GrokCredentialFailure, GrokCredentialRepository, GrokPlanCatalog, GrokSessionSelection,
    GrokSessionSelector, GrokSessionSelectorError, RotateManagedGrokCredential,
    UpdateGrokCredentialState,
};

use crate::support::{
    MemoryCooldownPort, MemoryGrokCatalogCache, MemoryProviderAccountStore, account_id,
    create_input, seed_input,
};

struct SchedulingCoordinator {
    signals: Mutex<BTreeMap<ProviderAccountId, AccountRuntimeSignals>>,
    scheduling_reads: AtomicU64,
    denied: Mutex<BTreeSet<ProviderAccountId>>,
    requests: Mutex<Vec<ProviderSchedulingLeaseRequest>>,
}

struct UnavailableBillingTransport;

impl GrokBillingTransport for UnavailableBillingTransport {
    fn execute(&self, _: GrokBillingRequest) -> GrokBillingTransportFuture<'_> {
        Box::pin(async {
            Err(GrokBillingTransportError::new(
                GrokBillingTransportErrorKind::Unavailable,
            ))
        })
    }
}

impl ProviderLeasePort for SchedulingCoordinator {
    fn load_state<'a>(
        &'a self,
        _: &'a ClientApiKeyId,
        _: &'a gateway_core::routing::ProviderKind,
        _: &'a [ProviderAccountId],
        _pool: gateway_core::provider_ports::ProviderConcurrencyPool,
    ) -> futures::future::BoxFuture<'a, Result<ProviderSchedulingState, ProviderStoreError>> {
        Box::pin(async move {
            Ok(ProviderSchedulingState::new(
                self.signals.lock().expect("signals").clone(),
                self.scheduling_reads.fetch_add(1, Ordering::SeqCst),
            ))
        })
    }

    fn try_acquire(
        &self,
        request: ProviderLeaseRequest,
    ) -> futures::future::BoxFuture<'_, Result<ProviderLeaseAcquisition, ProviderStoreError>> {
        Box::pin(async move {
            let ProviderLeaseRequest::Scheduling(request) = request else {
                panic!("expected scheduling lease request");
            };
            let denied = self
                .denied
                .lock()
                .expect("denied")
                .contains(request.account_id());
            self.requests.lock().expect("requests").push(request);
            Ok(if denied {
                ProviderLeaseAcquisition::Busy {
                    retry_after: Some(Duration::from_millis(25)),
                }
            } else {
                ProviderLeaseAcquisition::Acquired(Box::new(()))
            })
        })
    }
}

struct SelectorFixture {
    store: Arc<MemoryProviderAccountStore>,
    cache: Arc<MemoryGrokCatalogCache>,
    selector: GrokAccountSessionSelector,
    coordinator: Arc<SchedulingCoordinator>,
    cooldowns: Arc<MemoryCooldownPort>,
    feedback: Arc<AccountFeedbackStats>,
    affinity: Arc<crate::support::TestSessionAffinity>,
}

impl SelectorFixture {
    async fn new(suffixes: &[&str]) -> Self {
        let store = MemoryProviderAccountStore::shared();
        let account_store: Arc<dyn ProviderAccountStore> = store.clone();
        let repository = GrokCredentialRepository::new(account_store);
        let cache = MemoryGrokCatalogCache::shared();
        let mut signals = BTreeMap::new();
        for suffix in suffixes {
            let input = create_input(suffix, &format!("subject-{suffix}"));
            seed_input(&store, &input).await.expect("create account");
            repository
                .update_state(&UpdateGrokCredentialState {
                    account_id: input.account_id.clone(),
                    expected_revision: CredentialRevision::new(1).expect("revision"),
                    credential_state: CredentialState::Ready,
                    error_reason: None,
                    error_message: None,
                    observed_at: Utc::now(),
                })
                .await
                .expect("ready account");
            let account = store.account(&input.account_id).expect("created account");
            cache
                .replace(GrokPlanCatalog::new(
                    GrokCatalogScope::for_account(&account).expect("catalog scope"),
                    Utc::now(),
                    GrokCredentialCatalogSeed::new(["grok-4.5", "grok-4.6"], None)
                        .expect("catalog"),
                ))
                .await
                .expect("cache catalog");
            signals.insert(
                input.account_id,
                AccountRuntimeSignals {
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
            );
        }
        let coordinator = Arc::new(SchedulingCoordinator {
            signals: Mutex::new(signals),
            scheduling_reads: AtomicU64::default(),
            denied: Mutex::new(BTreeSet::new()),
            requests: Mutex::new(Vec::new()),
        });
        let cooldowns = Arc::new(MemoryCooldownPort::default());
        let catalog_cache: Arc<dyn GrokCredentialCatalogCache> = cache.clone();
        let lease_port: Arc<dyn ProviderLeasePort> = coordinator.clone();
        let quota = Arc::new(crate::support::grok_quota_service(
            repository.clone(),
            Arc::new(UnavailableBillingTransport),
        ));
        let feedback = Arc::new(AccountFeedbackStats::default());
        let affinity = Arc::new(crate::support::TestSessionAffinity::default());
        let selector = GrokAccountSessionSelector::new(
            gateway_core::routing::ProviderKind::new("xai").expect("provider"),
            repository.clone(),
            catalog_cache,
            quota,
            lease_port,
            cooldowns.clone(),
            Arc::clone(&feedback),
            affinity.clone(),
        );
        Self {
            store,
            cache,
            selector,
            coordinator,
            cooldowns,
            feedback,
            affinity,
        }
    }

    fn request(&self, excluded: BTreeSet<ProviderAccountId>) -> GrokSessionSelection {
        self.request_with_required(excluded, None)
    }

    fn request_with_required(
        &self,
        excluded: BTreeSet<ProviderAccountId>,
        required_account: Option<ProviderAccountId>,
    ) -> GrokSessionSelection {
        self.request_with_policy(excluded, required_account, RotationStrategy::Smart)
    }

    fn request_with_policy(
        &self,
        excluded: BTreeSet<ProviderAccountId>,
        required_account: Option<ProviderAccountId>,
        strategy: RotationStrategy,
    ) -> GrokSessionSelection {
        self.request_for_model_with_policy("grok-4.5", excluded, required_account, strategy)
    }

    fn request_for_model(
        &self,
        upstream_model: &str,
        required_account: Option<ProviderAccountId>,
    ) -> GrokSessionSelection {
        self.request_for_model_with_policy(
            upstream_model,
            BTreeSet::new(),
            required_account,
            RotationStrategy::Smart,
        )
    }

    fn request_for_model_with_policy(
        &self,
        upstream_model: &str,
        excluded: BTreeSet<ProviderAccountId>,
        required_account: Option<ProviderAccountId>,
        strategy: RotationStrategy,
    ) -> GrokSessionSelection {
        let provider = gateway_core::routing::ProviderKind::new("xai").expect("provider");
        let accounts = self
            .coordinator
            .signals
            .lock()
            .expect("signals")
            .keys()
            .cloned()
            .map(|account_id| {
                (
                    account_id,
                    RuntimeAccount::new(provider.clone(), BTreeSet::new()),
                )
            })
            .collect::<BTreeMap<_, _>>();
        GrokSessionSelection::new(
            UpstreamModelId::new(upstream_model).expect("model"),
            excluded,
            required_account,
            AccountSelectionPolicy::new(strategy, std::num::NonZeroU32::new(2).expect("limit")),
            SystemTime::now() + Duration::from_secs(30),
            Arc::new(FrozenAccountScope::new(
                Arc::new(RuntimeAccountDirectory::new(accounts)),
                ClientRoutingScope::all_accounts(),
            )),
            ClientApiKeyId::new("key_xai_selector").expect("client key"),
        )
    }

    async fn seed_quota(&self, id: &ProviderAccountId, used_percent: f64, reset_after: Duration) {
        let reset_at = (Utc::now()
            + chrono::Duration::from_std(reset_after).expect("valid reset duration"))
        .to_rfc3339();
        let document = serde_json::json!({
            "config": {
                "creditUsagePercent": used_percent,
                "currentPeriod": {
                    "type": "USAGE_PERIOD_TYPE_WEEKLY",
                    "start": Utc::now().to_rfc3339(),
                    "end": reset_at
                }
            }
        });
        let outcome = self
            .store
            .compare_and_swap_quota(QuotaObservation {
                merge_base: None,
                quota_pause: None,
                expected_connection: None,
                plan_type: None,
                account_id: id.clone(),
                expected_revision: CredentialRevision::new(1).expect("revision"),
                quota: OpaqueProviderData::new(document.as_object().expect("quota object").clone()),
                observed_at: SystemTime::now(),
                state: QuotaState::unknown(),
            })
            .await
            .expect("persist quota");
        assert_eq!(outcome, QuotaWriteOutcome::Updated);
    }
}

#[tokio::test]
async fn empty_frozen_scope_does_not_read_the_full_provider_pool() {
    let fixture = SelectorFixture::new(&["outside"]).await;
    fixture.coordinator.signals.lock().unwrap().clear();
    fixture.store.fail_provider_listing();
    for required in [None, Some(account_id("outside"))] {
        let request = fixture.request_with_required(BTreeSet::new(), required);
        assert!(matches!(
            fixture.selector.select(request).await,
            Err(GrokSessionSelectorError::NoEligibleSession)
        ));
    }
}

#[tokio::test]
async fn standalone_selection_stops_before_leasing_when_the_deadline_has_elapsed() {
    let fixture = SelectorFixture::new(&["expired"]).await;
    let request = fixture.request(BTreeSet::new());
    let expired = GrokSessionSelection::new(
        request.upstream_model().clone(),
        BTreeSet::new(),
        None,
        request.account_selection_policy(),
        SystemTime::UNIX_EPOCH,
        request.account_scope().clone(),
        request.client_api_key_id().clone(),
    );
    assert!(matches!(
        fixture.selector.select(expired).await,
        Err(GrokSessionSelectorError::Timeout)
    ));
    assert!(fixture.coordinator.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn required_account_overrides_smart_selection_without_fallback() {
    let fixture = SelectorFixture::new(&["required-busy", "required-idle"]).await;
    fixture
        .coordinator
        .signals
        .lock()
        .expect("signals")
        .get_mut(&account_id("required-busy"))
        .expect("busy signal")
        .in_flight = 1;
    let required = account_id("required-busy");
    let session = fixture
        .selector
        .select(fixture.request_with_required(BTreeSet::new(), Some(required.clone())))
        .await
        .expect("required session");
    assert_eq!(session.account_id(), &required);

    fixture
        .coordinator
        .denied
        .lock()
        .expect("denied")
        .insert(required.clone());
    assert!(matches!(
        fixture
            .selector
            .select(fixture.request_with_required(BTreeSet::new(), Some(required)))
            .await,
        Err(GrokSessionSelectorError::CapacityUnavailable { .. })
    ));
}

#[tokio::test]
async fn selector_uses_the_account_concurrency_override_for_the_redis_lease() {
    let fixture = SelectorFixture::new(&["concurrency-override"]).await;
    let account = account_id("concurrency-override");
    fixture.store.set_scheduling(
        &account,
        Some(AccountConcurrencyLimit::new(7).expect("concurrency override")),
        AccountWeight::DEFAULT,
    );

    fixture
        .selector
        .select(fixture.request(BTreeSet::new()))
        .await
        .expect("select account");

    let requests = fixture.coordinator.requests.lock().expect("requests");
    assert_eq!(requests[0].max_concurrent().get(), 7);
}

#[tokio::test]
async fn unauthorized_feedback_records_runtime_cooldown_without_persisting_account_state() {
    let fixture = SelectorFixture::new(&["feedback-a", "feedback-b"]).await;
    let session = fixture
        .selector
        .select(fixture.request(BTreeSet::new()))
        .await
        .expect("session");
    let selected = session.account_id().clone();
    fixture
        .selector
        .record_failure(&session, GrokCredentialFailure::Unauthorized)
        .await;
    assert_eq!(
        fixture
            .store
            .account(&selected)
            .expect("selected")
            .credential_state(),
        CredentialState::Ready
    );
    let other = [account_id("feedback-a"), account_id("feedback-b")]
        .into_iter()
        .find(|id| id != &selected)
        .expect("other account");
    assert_eq!(
        fixture
            .store
            .account(&other)
            .expect("other")
            .credential_state(),
        CredentialState::Ready
    );
    assert!(
        fixture
            .cooldowns
            .cooldown(&selected)
            .is_some_and(|cooldown| cooldown.until() > SystemTime::now())
    );
}

#[tokio::test]
async fn error_protection_waits_for_probe_before_resuming_account_selection() {
    use gateway_core::provider_ports::{
        ProviderCooldown, ProviderCooldownKind, ProviderCooldownPort,
    };

    let fixture = SelectorFixture::new(&["protected", "available"]).await;
    let protected = account_id("protected");
    let revision = CredentialRevision::new(1).expect("revision");
    fixture
        .cooldowns
        .put_if_later(ProviderCooldown::new_with_kind(
            protected.clone(),
            revision,
            SystemTime::now() - Duration::from_secs(1),
            ProviderCooldownKind::ErrorProtectionProbe,
        ))
        .await
        .expect("freeze awaiting probe");

    assert!(matches!(
        fixture
            .selector
            .select(fixture.request_with_required(BTreeSet::new(), Some(protected.clone())))
            .await,
        Err(GrokSessionSelectorError::AccountCoolingDown { retry_after: None })
    ));
    let selected = fixture
        .selector
        .select(fixture.request(BTreeSet::new()))
        .await
        .expect("other account remains available");
    assert_eq!(selected.account_id(), &account_id("available"));

    fixture
        .cooldowns
        .clear(&protected, revision)
        .await
        .expect("probe recovery");
    let recovered = fixture
        .selector
        .select(fixture.request_with_required(BTreeSet::new(), Some(protected.clone())))
        .await
        .expect("recovered account is eligible");
    assert_eq!(recovered.account_id(), &protected);
}

#[tokio::test]
async fn account_scoped_cooldown_survives_credential_rotation() {
    let fixture = SelectorFixture::new(&["revision-fence"]).await;
    let id = account_id("revision-fence");
    let session = fixture
        .selector
        .select(fixture.request(BTreeSet::new()))
        .await
        .expect("session");
    fixture
        .selector
        .record_failure(
            &session,
            GrokCredentialFailure::RateLimited {
                retry_after: Some(Duration::from_secs(60)),
            },
        )
        .await;

    let current = fixture
        .store
        .load_credential(&id, CredentialRevision::new(1).expect("revision"))
        .await
        .expect("current credential");
    let prepared = GrokCredentialAdmin
        .prepare_rotation(&RotateManagedGrokCredential {
            current,
            secret: provider_xai::GrokOAuthSecret {
                access_token: provider_xai::SecretValue::new("new-access"),
                refresh_token: provider_xai::SecretValue::new("new-refresh"),
                id_token: None,
                scope: provider_xai::OFFICIAL_SCOPES.join(" "),
            },
            verified_account: crate::support::profile("subject-revision-fence"),
        })
        .expect("rotate");
    assert!(matches!(
        fixture
            .store
            .compare_and_swap_credential(prepared.credential)
            .await
            .expect("persist rotation"),
        CredentialCasOutcome::Updated(revision) if revision.get() == 2
    ));

    // 账号级限流冷却跨凭据轮换保留：轮换后仍被冷却排除
    assert!(matches!(
        fixture
            .selector
            .select(fixture.request(BTreeSet::new()))
            .await,
        Err(GrokSessionSelectorError::AccountCoolingDown { .. })
    ));
    let account = fixture.store.account(&id).expect("rotated account");
    assert_eq!(account.revision().get(), 2);
    assert_eq!(account.credential_state(), CredentialState::Ready);
}

#[tokio::test]
async fn rate_limit_cools_the_account_without_invalidating_credentials() {
    let fixture = SelectorFixture::new(&["rate-limit", "available"]).await;
    let session = fixture
        .selector
        .select(fixture.request(BTreeSet::new()))
        .await
        .expect("session");
    let selected = session.account_id().clone();
    fixture
        .selector
        .record_failure(
            &session,
            GrokCredentialFailure::RateLimited {
                retry_after: Some(Duration::from_secs(5)),
            },
        )
        .await;
    let account = fixture.store.account(&selected).expect("account");
    assert_eq!(account.credential_state(), CredentialState::Ready);
    assert!(
        fixture
            .cooldowns
            .cooldown(&selected)
            .is_some_and(|cooldown| cooldown.until() > SystemTime::now())
    );
    let next = fixture
        .selector
        .select(fixture.request(BTreeSet::new()))
        .await
        .expect("runtime cooldown should leave the other account available");
    assert_ne!(next.account_id(), &selected);

    fixture.selector.record_success(&session).await;
    assert_eq!(
        fixture
            .store
            .account(&selected)
            .expect("account")
            .credential_state(),
        CredentialState::Ready
    );
}

#[tokio::test]
async fn model_quota_feedback_writes_model_scoped_cooldown_without_blocking_other_models() {
    let fixture = SelectorFixture::new(&["model-quota", "available"]).await;
    let failed_model = UpstreamModelId::new("grok-4.5").expect("failed model");
    let session = fixture
        .selector
        .select(fixture.request_for_model(failed_model.as_str(), None))
        .await
        .expect("session");
    let selected = session.account_id().clone();
    fixture
        .selector
        .record_failure(
            &session,
            GrokCredentialFailure::ModelQuotaExhausted {
                upstream_model: failed_model.clone(),
                retry_after: None,
            },
        )
        .await;

    let account = fixture.store.account(&selected).expect("selected account");
    assert_eq!(account.credential_state(), CredentialState::Ready);
    let minimum_until = SystemTime::now() + Duration::from_secs(9 * 60);
    let scope = ProviderCooldownScope::upstream_model(failed_model);
    // model-scoped cooldown：目标模型被排除，账号级无 cooldown
    assert!(
        fixture
            .cooldowns
            .scoped_cooldown(&selected, &scope)
            .is_some_and(|cooldown| cooldown.until() > minimum_until)
    );
    assert!(fixture.cooldowns.cooldown(&selected).is_none());
    // 失败模型不可选（ModelCoolingDown 由 model-scoped cooldown 派生）
    assert!(matches!(
        fixture
            .selector
            .select(fixture.request_for_model("grok-4.5", Some(selected.clone())))
            .await,
        Err(GrokSessionSelectorError::ModelCoolingDown {
            retry_after: Some(_)
        })
    ));
    // 另一模型不受 model cooldown 影响：同一账号在 grok-4.6 下仍可选
    let other_model = fixture
        .selector
        .select(fixture.request_for_model("grok-4.6", Some(selected.clone())))
        .await
        .expect("model-scoped cooldown must not block other models");
    assert_eq!(other_model.account_id(), &selected);

    // 同批内另一个账号的整号冷却更长，未固定账号时仍按先恢复的模型返回
    let available = fixture
        .selector
        .select(fixture.request(BTreeSet::new()))
        .await
        .expect("the other account can still serve grok-4.5");
    assert_ne!(available.account_id(), &selected);
    fixture
        .selector
        .record_failure(
            &available,
            GrokCredentialFailure::RateLimited {
                retry_after: Some(Duration::from_secs(1800)),
            },
        )
        .await;
    assert!(matches!(
        fixture
            .selector
            .select(fixture.request(BTreeSet::new()))
            .await,
        Err(GrokSessionSelectorError::ModelCoolingDown { .. })
    ));
    assert!(matches!(
        fixture
            .selector
            .select(fixture.request_for_model("grok-4.5", Some(available.account_id().clone())))
            .await,
        Err(GrokSessionSelectorError::AccountCoolingDown { .. })
    ));
}

#[tokio::test]
async fn model_access_feedback_reports_model_cooldown_without_blocking_the_account() {
    let fixture = SelectorFixture::new(&["model-access"]).await;
    let model = UpstreamModelId::new("grok-4.5").expect("model");
    let session = fixture
        .selector
        .select(fixture.request_for_model(model.as_str(), None))
        .await
        .expect("session");
    fixture
        .selector
        .record_failure(
            &session,
            GrokCredentialFailure::ModelAccessDenied {
                upstream_model: model,
                retry_after: None,
            },
        )
        .await;

    assert_eq!(
        fixture
            .store
            .account(session.account_id())
            .expect("account")
            .credential_state(),
        CredentialState::Ready
    );
    assert!(matches!(
        fixture
            .selector
            .select(fixture.request_for_model("grok-4.5", None))
            .await,
        Err(GrokSessionSelectorError::ModelCoolingDown {
            retry_after: Some(_)
        })
    ));
}

#[tokio::test]
async fn model_capacity_only_spares_other_models_for_multi_agent_requests() {
    for (model, model_scoped) in [("grok-4.5", false), ("grok-4.5-multi-agent", true)] {
        let fixture = SelectorFixture::new(&["capacity"]).await;
        let account = fixture.store.account(&account_id("capacity")).unwrap();
        fixture
            .cache
            .replace(GrokPlanCatalog::new(
                GrokCatalogScope::for_account(&account).unwrap(),
                Utc::now(),
                GrokCredentialCatalogSeed::new([model, "grok-4.6"], None).unwrap(),
            ))
            .await
            .unwrap();
        let session = fixture
            .selector
            .select(fixture.request_for_model(model, None))
            .await
            .unwrap();
        fixture
            .selector
            .record_failure(
                &session,
                GrokCredentialFailure::ModelCapacity {
                    upstream_model: UpstreamModelId::new(model).unwrap(),
                },
            )
            .await;
        let blocked = fixture
            .selector
            .select(fixture.request_for_model(model, None))
            .await;
        let other = fixture
            .selector
            .select(fixture.request_for_model("grok-4.6", None))
            .await;
        if model_scoped {
            assert!(matches!(
                blocked,
                Err(GrokSessionSelectorError::ModelCoolingDown { .. })
            ));
            assert_eq!(other.unwrap().account_id(), account.id());
        } else {
            for result in [blocked, other] {
                assert!(matches!(
                    result,
                    Err(GrokSessionSelectorError::AccountCoolingDown { .. })
                ));
            }
        }
    }
}

#[tokio::test]
async fn interrupted_stream_triggers_a_short_account_cooldown() {
    let fixture = SelectorFixture::new(&["stream-interrupted"]).await;
    let session = fixture
        .selector
        .select(fixture.request(BTreeSet::new()))
        .await
        .expect("session");
    fixture
        .selector
        .record_failure(&session, GrokCredentialFailure::StreamInterrupted)
        .await;

    let account = fixture
        .store
        .account(session.account_id())
        .expect("account");
    assert_eq!(account.credential_state(), CredentialState::Ready);
    assert!(
        fixture
            .cooldowns
            .cooldown(session.account_id())
            .is_some_and(|cooldown| cooldown.until() > SystemTime::now())
    );
    let retry_after = match fixture
        .selector
        .select(fixture.request(BTreeSet::new()))
        .await
    {
        Err(GrokSessionSelectorError::AccountCoolingDown { retry_after }) => retry_after,
        other => panic!("expected AccountCoolingDown, got {other:?}"),
    };
    let retry_after = retry_after.expect("retry_after");
    assert!(retry_after <= Duration::from_secs(30));
}

#[tokio::test]
async fn quota_feedback_should_follow_the_account_across_a_credential_rotation() {
    let fixture = SelectorFixture::new(&["quota-rotation"]).await;
    let id = account_id("quota-rotation");
    let session = fixture
        .selector
        .select(fixture.request(BTreeSet::new()))
        .await
        .expect("session");
    let current = fixture
        .store
        .load_credential(&id, CredentialRevision::new(1).expect("revision"))
        .await
        .expect("current credential");
    let prepared = GrokCredentialAdmin
        .prepare_rotation(&RotateManagedGrokCredential {
            current,
            secret: provider_xai::GrokOAuthSecret {
                access_token: provider_xai::SecretValue::new("new-access"),
                refresh_token: provider_xai::SecretValue::new("new-refresh"),
                id_token: None,
                scope: provider_xai::OFFICIAL_SCOPES.join(" "),
            },
            verified_account: crate::support::profile("subject-quota-rotation"),
        })
        .expect("rotate");
    fixture
        .store
        .compare_and_swap_credential(prepared.credential)
        .await
        .expect("persist rotation");

    fixture
        .selector
        .record_failure(&session, GrokCredentialFailure::FreeQuotaExhausted)
        .await;

    assert_eq!(
        fixture
            .store
            .account(&id)
            .expect("account")
            .quota()
            .access(),
        QuotaAccessState::Exhausted
    );
}

#[tokio::test]
async fn confirmed_quota_exhaustion_is_cleared_by_a_later_success() {
    for failure in [
        GrokCredentialFailure::QuotaExhausted,
        GrokCredentialFailure::FreeQuotaExhausted,
    ] {
        let fixture = SelectorFixture::new(&["quota"]).await;
        let session = fixture
            .selector
            .select(fixture.request(BTreeSet::new()))
            .await
            .expect("session");
        let access = || {
            fixture
                .store
                .account(session.account_id())
                .expect("account")
                .quota()
                .access()
        };

        fixture.selector.record_failure(&session, failure).await;
        assert_eq!(access(), QuotaAccessState::Exhausted);

        fixture.selector.record_success(&session).await;
        assert_eq!(access(), QuotaAccessState::Allowed);
    }
}

#[tokio::test]
async fn excluded_account_is_never_selected_again() {
    let fixture = SelectorFixture::new(&["excluded"]).await;
    let excluded = BTreeSet::from([account_id("excluded")]);
    assert!(matches!(
        fixture.selector.select(fixture.request(excluded)).await,
        Err(GrokSessionSelectorError::NoEligibleSession)
    ));
}

#[tokio::test]
async fn capacity_denial_returns_minimum_retry_without_upstream_send() {
    let fixture = SelectorFixture::new(&["denied-a", "denied-b"]).await;
    fixture
        .coordinator
        .denied
        .lock()
        .expect("denied")
        .extend([account_id("denied-a"), account_id("denied-b")]);
    assert!(matches!(
        fixture
            .selector
            .select(fixture.request(BTreeSet::new()))
            .await,
        Err(GrokSessionSelectorError::CapacityUnavailable {
            retry_after: Some(value)
        }) if value == Duration::from_millis(25)
    ));
}

#[tokio::test]
async fn smart_strategy_prefers_lower_in_flight_account() {
    let fixture = SelectorFixture::new(&["busy", "idle"]).await;
    fixture
        .coordinator
        .signals
        .lock()
        .expect("signals")
        .get_mut(&account_id("busy"))
        .expect("busy signal")
        .in_flight = 1;
    let session = fixture
        .selector
        .select(fixture.request(BTreeSet::new()))
        .await
        .expect("session");
    assert_eq!(session.account_id(), &account_id("idle"));
}

#[tokio::test]
async fn stale_catalog_revision_does_not_block_transparent_request() {
    let fixture = SelectorFixture::new(&["catalog-stale"]).await;
    let id = account_id("catalog-stale");
    let current = fixture
        .store
        .load_credential(&id, CredentialRevision::new(1).expect("revision"))
        .await
        .expect("current credential");
    let prepared = GrokCredentialAdmin
        .prepare_rotation(&RotateManagedGrokCredential {
            current,
            secret: provider_xai::GrokOAuthSecret {
                access_token: provider_xai::SecretValue::new("new-access"),
                refresh_token: provider_xai::SecretValue::new("new-refresh"),
                id_token: None,
                scope: provider_xai::OFFICIAL_SCOPES.join(" "),
            },
            verified_account: crate::support::profile("subject-catalog-stale"),
        })
        .expect("rotate");
    assert!(matches!(
        fixture
            .store
            .compare_and_swap_credential(prepared.credential)
            .await
            .expect("persist rotation"),
        CredentialCasOutcome::Updated(revision) if revision.get() == 2
    ));
    let session = fixture
        .selector
        .select(fixture.request(BTreeSet::new()))
        .await
        .expect("stale auxiliary catalog must not block selection");
    assert_eq!(session.account_id(), &id);
}

#[tokio::test]
async fn explicit_catalog_non_membership_excludes_only_unsupported_account() {
    let fixture = SelectorFixture::new(&["aaa-unsupported", "zzz-supported"]).await;
    let supported_id = account_id("zzz-supported");
    let supported = fixture
        .store
        .account(&supported_id)
        .expect("supported account");
    fixture
        .store
        .update_account(ProviderAccountUpdate {
            account_id: supported_id.clone(),
            name: supported.name().to_owned(),
            email: supported.email().map(str::to_owned),
            plan_type: Some("premium".to_owned()),
        })
        .await
        .expect("move supported account to another plan");
    let unsupported = fixture
        .store
        .account(&account_id("aaa-unsupported"))
        .expect("unsupported account");
    let supported = fixture
        .store
        .account(&supported_id)
        .expect("supported account");
    fixture
        .cache
        .replace(GrokPlanCatalog::new(
            GrokCatalogScope::for_account(&unsupported).expect("catalog scope"),
            Utc::now(),
            GrokCredentialCatalogSeed::new(["grok-other"], None).expect("catalog"),
        ))
        .await
        .expect("replace catalog");
    fixture
        .cache
        .replace(GrokPlanCatalog::new(
            GrokCatalogScope::for_account(&supported).expect("catalog scope"),
            Utc::now(),
            GrokCredentialCatalogSeed::new(["grok-4.5"], None).expect("catalog"),
        ))
        .await
        .expect("cache supported plan");

    let session = fixture
        .selector
        .select(fixture.request(BTreeSet::new()))
        .await
        .expect("supported account");

    assert_eq!(session.account_id(), &account_id("zzz-supported"));
}

#[tokio::test]
async fn catalog_rejects_unlisted_models_but_does_not_share_unknown_plan_entitlements() {
    let fixture = SelectorFixture::new(&["catalog-account"]).await;
    let id = account_id("catalog-account");
    let account = fixture.store.account(&id).unwrap();
    let seed = GrokCredentialCatalogSeed::new(["grok-4.5"], None).unwrap();
    fixture
        .cache
        .replace(GrokPlanCatalog::new(
            GrokCatalogScope::for_account(&account).unwrap(),
            Utc::now(),
            seed.clone(),
        ))
        .await
        .unwrap();
    let request = || {
        fixture.request_for_model_with_policy(
            "grok-unlisted",
            BTreeSet::new(),
            None,
            RotationStrategy::Smart,
        )
    };
    assert!(matches!(
        fixture.selector.select(request()).await,
        Err(GrokSessionSelectorError::NoEligibleSession)
    ));
    assert!(fixture.coordinator.requests.lock().unwrap().is_empty());
    fixture
        .store
        .update_account(ProviderAccountUpdate {
            account_id: id.clone(),
            name: account.name().to_owned(),
            email: account.email().map(str::to_owned),
            plan_type: None,
        })
        .await
        .unwrap();
    let account = fixture.store.account(&id).unwrap();
    fixture
        .cache
        .replace(GrokPlanCatalog::new(
            GrokCatalogScope::for_account(&account).unwrap(),
            Utc::now(),
            seed,
        ))
        .await
        .unwrap();
    let session = fixture.selector.select(request()).await.unwrap();
    assert_eq!(session.account_id(), &id);
}

#[tokio::test]
async fn smart_strategy_uses_fresh_provider_quota_after_load_ties() {
    let fixture = SelectorFixture::new(&["aaa-low-quota", "zzz-high-quota"]).await;
    fixture
        .seed_quota(&account_id("aaa-low-quota"), 90.0, Duration::from_secs(600))
        .await;
    fixture
        .seed_quota(
            &account_id("zzz-high-quota"),
            10.0,
            Duration::from_secs(600),
        )
        .await;

    let session = fixture
        .selector
        .select(fixture.request(BTreeSet::new()))
        .await
        .expect("quota-ranked account");

    assert_eq!(session.account_id(), &account_id("zzz-high-quota"));
}

#[tokio::test]
async fn smart_strategy_uses_common_account_health_feedback() {
    let fixture = SelectorFixture::new(&["aaa-unhealthy", "zzz-healthy"]).await;
    let provider = gateway_core::routing::ProviderKind::new("xai").expect("provider");
    let unhealthy = account_id("aaa-unhealthy");
    for _ in 0..4 {
        fixture.feedback.report(
            &provider,
            &unhealthy,
            AccountAttemptFeedback::Failed {
                first_output_ms: None,
            },
        );
    }

    let session = fixture
        .selector
        .select(fixture.request(BTreeSet::new()))
        .await
        .expect("healthy account");

    assert_eq!(session.account_id(), &account_id("zzz-healthy"));
}

#[tokio::test]
async fn smart_strategy_never_reuses_quota_projection_after_credential_rotation() {
    let fixture = SelectorFixture::new(&["aaa-stale-high", "zzz-current-known"]).await;
    let stale = account_id("aaa-stale-high");
    fixture
        .seed_quota(&stale, 5.0, Duration::from_secs(600))
        .await;
    fixture
        .seed_quota(
            // 剩余 75% 低于旧观测的 95%，但高于观测失效后的未知额度中性值
            &account_id("zzz-current-known"),
            25.0,
            Duration::from_secs(600),
        )
        .await;
    let first = fixture
        .selector
        .select(fixture.request(BTreeSet::new()))
        .await
        .expect("initial quota-ranked account");
    assert_eq!(first.account_id(), &stale);
    drop(first);

    let current = fixture
        .store
        .load_credential(&stale, CredentialRevision::new(1).expect("revision"))
        .await
        .expect("current credential");
    let prepared = GrokCredentialAdmin
        .prepare_rotation(&RotateManagedGrokCredential {
            current,
            secret: provider_xai::GrokOAuthSecret {
                access_token: provider_xai::SecretValue::new("rotated-access"),
                refresh_token: provider_xai::SecretValue::new("rotated-refresh"),
                id_token: None,
                scope: provider_xai::OFFICIAL_SCOPES.join(" "),
            },
            verified_account: crate::support::profile("subject-aaa-stale-high"),
        })
        .expect("rotate");
    let outcome = fixture
        .store
        .compare_and_swap_credential(prepared.credential)
        .await
        .expect("persist rotation");
    assert!(matches!(outcome, CredentialCasOutcome::Updated(revision) if revision.get() == 2));

    let selected = fixture
        .selector
        .select(fixture.request(BTreeSet::new()))
        .await
        .expect("current quota-ranked account");

    assert_eq!(selected.account_id(), &account_id("zzz-current-known"));
}

#[tokio::test]
async fn quota_reset_strategy_uses_provider_reported_earliest_reset() {
    let fixture = SelectorFixture::new(&["aaa-later-reset", "zzz-earlier-reset"]).await;
    fixture
        .seed_quota(
            &account_id("aaa-later-reset"),
            10.0,
            Duration::from_secs(1_200),
        )
        .await;
    fixture
        .seed_quota(
            &account_id("zzz-earlier-reset"),
            90.0,
            Duration::from_secs(600),
        )
        .await;
    let request =
        fixture.request_with_policy(BTreeSet::new(), None, RotationStrategy::QuotaResetPriority);

    let session = fixture
        .selector
        .select(request)
        .await
        .expect("reset-ranked account");

    assert_eq!(session.account_id(), &account_id("zzz-earlier-reset"));
}

#[tokio::test]
async fn bare_402_cooldown_expires_and_account_recovers_without_persisted_exhaustion() {
    let fixture = SelectorFixture::new(&["payment-recover", "available"]).await;
    let session = fixture
        .selector
        .select(fixture.request(BTreeSet::new()))
        .await
        .expect("session");
    let selected = session.account_id().clone();
    fixture
        .selector
        .record_failure(
            &session,
            GrokCredentialFailure::PaymentRequired {
                retry_after: Some(Duration::from_secs(1)),
            },
        )
        .await;

    let account = fixture.store.account(&selected).expect("account");
    assert_eq!(account.credential_state(), CredentialState::Ready);
    assert_ne!(account.quota().access(), QuotaAccessState::Exhausted);
    assert!(
        fixture
            .cooldowns
            .cooldown(&selected)
            .is_some_and(|cooldown| cooldown.until() > SystemTime::now())
    );
    let next = fixture
        .selector
        .select(fixture.request(BTreeSet::new()))
        .await
        .expect("another account available during cooldown");
    assert_ne!(next.account_id(), &selected);

    tokio::time::sleep(Duration::from_millis(1_100)).await;
    let recovered = fixture
        .selector
        .select(fixture.request(BTreeSet::new()))
        .await
        .expect("account recovers after cooldown expiry");
    assert_eq!(recovered.account_id(), &selected);
}

fn queue_request(fixture: &SelectorFixture, timeout: Duration) -> GrokSessionSelection {
    let request = fixture.request(BTreeSet::new());
    GrokSessionSelection::new(
        request.upstream_model().clone(),
        BTreeSet::new(),
        None,
        request
            .account_selection_policy()
            .with_queue(gateway_core::concurrency::ConcurrencyQueuePolicy {
                max_waiting: 1,
                timeout,
            })
            .with_smart_scheduling(
                gateway_core::account::SmartSchedulingConfig::new([1.0, 0.8, 1.0, 0.5, 1.0, 1.0])
                    .unwrap(),
            ),
        request.deadline(),
        request.account_scope().clone(),
        request.client_api_key_id().clone(),
    )
}

#[tokio::test]
async fn smart_queue_weight_changes_the_selected_wait_queue_and_respects_required_account() {
    use futures::FutureExt;
    for queue_weight in [0.0, 0.2] {
        let fixture = SelectorFixture::new(&["healthy", "unhealthy"]).await;
        let healthy = account_id("healthy");
        for signal in fixture.coordinator.signals.lock().unwrap().values_mut() {
            signal.in_flight = 2;
        }
        for _ in 0..4 {
            fixture.feedback.report(
                &gateway_core::routing::ProviderKind::new("xai").unwrap(),
                &account_id("unhealthy"),
                AccountAttemptFeedback::Failed {
                    first_output_ms: None,
                },
            );
        }
        let make_request = |required| {
            let request = fixture.request(BTreeSet::new());
            GrokSessionSelection::new(
                request.upstream_model().clone(),
                BTreeSet::new(),
                required,
                request
                    .account_selection_policy()
                    .with_queue(gateway_core::concurrency::ConcurrencyQueuePolicy {
                        max_waiting: 2,
                        timeout: Duration::from_secs(2),
                    })
                    .with_smart_scheduling(
                        gateway_core::account::SmartSchedulingConfig::new([
                            0.0,
                            0.0,
                            1.0,
                            0.0,
                            0.0,
                            queue_weight,
                        ])
                        .unwrap(),
                    ),
                request.deadline(),
                request.account_scope().clone(),
                request.client_api_key_id().clone(),
            )
        };
        let mut head = fixture.selector.select(make_request(Some(healthy.clone())));
        assert!(head.as_mut().now_or_never().is_none());
        let mut next = fixture.selector.select(make_request(None));
        assert!(next.as_mut().now_or_never().is_none());
        let mut probe = fixture.selector.select(make_request(Some(healthy.clone())));
        match probe.as_mut().now_or_never() {
            Some(Err(GrokSessionSelectorError::QueueRejected(
                gateway_core::concurrency::QueueRejection::Full,
            ))) => assert!(queue_weight > 0.0),
            None => assert_eq!(queue_weight, 0.0),
            other => panic!("unexpected queue probe: {other:?}"),
        }
        drop(probe);
        // 其他账号先空闲不能解除 required account 限制
        fixture
            .coordinator
            .signals
            .lock()
            .unwrap()
            .get_mut(&account_id("unhealthy"))
            .unwrap()
            .in_flight = 0;
        // 普通请求即使排在固定账号请求之后，也能在晋升前取得其他账号的空位
        assert_eq!(next.await.unwrap().account_id(), &account_id("unhealthy"));
        assert!(head.as_mut().now_or_never().is_none());
        fixture
            .coordinator
            .signals
            .lock()
            .unwrap()
            .get_mut(&healthy)
            .unwrap()
            .in_flight = 0;
        assert_eq!(head.await.unwrap().account_id(), &healthy);
    }
}

#[tokio::test]
async fn saturated_account_snapshot_queues_and_rechecks_live_capacity() {
    use futures::FutureExt;
    let fixture = SelectorFixture::new(&["queue"]).await;
    let id = account_id("queue");
    fixture
        .coordinator
        .signals
        .lock()
        .unwrap()
        .get_mut(&id)
        .unwrap()
        .in_flight = 2;
    let mut first = fixture
        .selector
        .select(queue_request(&fixture, Duration::from_secs(2)));
    assert!(first.as_mut().now_or_never().is_none());
    assert!(
        fixture.coordinator.requests.lock().unwrap().is_empty(),
        "a full snapshot must wait before attempting a lease"
    );
    let rejected = fixture
        .selector
        .select(queue_request(&fixture, Duration::from_secs(2)))
        .await
        .err()
        .unwrap();
    assert!(matches!(
        rejected,
        GrokSessionSelectorError::QueueRejected(gateway_core::concurrency::QueueRejection::Full)
    ));
    fixture
        .coordinator
        .signals
        .lock()
        .unwrap()
        .get_mut(&id)
        .unwrap()
        .in_flight = 0;
    let selected = first.await.unwrap();
    assert_eq!(selected.account_id(), &id);
}

#[tokio::test]
async fn waiting_session_rechecks_model_cooldown_before_leasing_a_free_slot() {
    use futures::FutureExt;
    let fixture = SelectorFixture::new(&["model-busy"]).await;
    let session = fixture
        .selector
        .select(fixture.request(BTreeSet::new()))
        .await
        .unwrap();
    let set_in_flight = |count| {
        fixture
            .coordinator
            .signals
            .lock()
            .unwrap()
            .get_mut(session.account_id())
            .unwrap()
            .in_flight = count;
    };
    set_in_flight(2);
    let request = queue_request(&fixture, Duration::from_secs(2));
    let model = request.upstream_model().clone();
    let mut pending = fixture.selector.select(request);
    assert!(pending.as_mut().now_or_never().is_none());
    fixture
        .selector
        .record_failure(
            &session,
            GrokCredentialFailure::ModelQuotaExhausted {
                upstream_model: model,
                retry_after: Some(Duration::from_secs(60)),
            },
        )
        .await;
    set_in_flight(0);
    assert!(matches!(
        pending.await,
        Err(GrokSessionSelectorError::ModelCoolingDown {
            retry_after: Some(_)
        })
    ));
    assert_eq!(fixture.coordinator.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn account_queue_timeout_reselects_only_if_enabled_and_not_pinned() {
    use futures::FutureExt;
    let fixture = SelectorFixture::new(&["first", "spare"]).await;
    let first = account_id("first");
    let spare = account_id("spare");
    for (enabled, pinned) in [(true, false), (true, true), (false, false)] {
        let base = queue_request(&fixture, Duration::from_millis(30));
        let req = GrokSessionSelection::new(
            base.upstream_model().clone(),
            BTreeSet::new(),
            pinned.then_some(first.clone()),
            base.account_selection_policy()
                .with_switch_account_on_queue_failure(enabled),
            base.deadline(),
            base.account_scope().clone(),
            base.client_api_key_id().clone(),
        );
        for signal in fixture.coordinator.signals.lock().unwrap().values_mut() {
            signal.in_flight = 2;
        }
        let mut pending = fixture.selector.select(req);
        assert!(pending.as_mut().now_or_never().is_none());
        fixture
            .coordinator
            .signals
            .lock()
            .unwrap()
            .get_mut(&spare)
            .unwrap()
            .in_flight = 0;
        if enabled && !pinned {
            assert_eq!(pending.await.unwrap().account_id(), &spare);
        } else {
            assert!(matches!(
                pending.await,
                Err(GrokSessionSelectorError::QueueRejected(
                    gateway_core::concurrency::QueueRejection::Timeout
                ))
            ));
        }
    }
}

#[tokio::test]
async fn account_queue_cancel_reclaims_capacity_and_does_not_wait_for_upstream_cooldown() {
    use futures::FutureExt;
    let fixture = SelectorFixture::new(&["queue-cancel"]).await;
    let id = account_id("queue-cancel");
    let session = fixture
        .selector
        .select(fixture.request(BTreeSet::new()))
        .await
        .unwrap();
    fixture
        .coordinator
        .signals
        .lock()
        .unwrap()
        .get_mut(&id)
        .unwrap()
        .in_flight = 2;
    let mut pending = fixture
        .selector
        .select(queue_request(&fixture, Duration::from_secs(2)));
    assert!(pending.as_mut().now_or_never().is_none());
    drop(pending);
    let timeout = fixture
        .selector
        .select(queue_request(&fixture, Duration::from_millis(20)))
        .await
        .err()
        .unwrap();
    assert!(matches!(
        timeout,
        GrokSessionSelectorError::QueueRejected(gateway_core::concurrency::QueueRejection::Timeout)
    ));
    fixture
        .selector
        .record_failure(
            &session,
            GrokCredentialFailure::RateLimited {
                retry_after: Some(Duration::from_secs(60)),
            },
        )
        .await;
    let error = fixture
        .selector
        .select(queue_request(&fixture, Duration::from_secs(2)))
        .await
        .err()
        .unwrap();
    assert!(matches!(
        error,
        GrokSessionSelectorError::AccountCoolingDown { .. }
    ));
}

#[tokio::test]
async fn model_access_excludes_a_required_xai_account_before_acquiring_a_lease() {
    use gateway_core::account::{AccountModelAccess, AccountModelAccessMode};
    let fixture = SelectorFixture::new(&["model-restricted", "model-allowed"]).await;
    let restricted = account_id("model-restricted");
    let allowed = account_id("model-allowed");
    let provider = gateway_core::routing::ProviderKind::new("xai").expect("provider");
    let scope = Arc::new(FrozenAccountScope::new(
        Arc::new(RuntimeAccountDirectory::new(BTreeMap::from([
            (
                restricted.clone(),
                RuntimeAccount::new(provider.clone(), BTreeSet::new()).with_model_access(
                    AccountModelAccess::new(
                        AccountModelAccessMode::Denylist,
                        vec!["grok-4.5".to_owned()],
                    )
                    .expect("policy"),
                ),
            ),
            (
                allowed.clone(),
                RuntimeAccount::new(provider, BTreeSet::new()),
            ),
        ]))),
        ClientRoutingScope::all_accounts(),
    ));
    for (required, succeeds) in [(Some(restricted), false), (None, true)] {
        let request = GrokSessionSelection::new(
            UpstreamModelId::new("grok-4.5").expect("model"),
            BTreeSet::new(),
            required,
            AccountSelectionPolicy::new(
                RotationStrategy::Smart,
                std::num::NonZeroU32::new(2).expect("limit"),
            )
            .with_queue(gateway_core::concurrency::ConcurrencyQueuePolicy {
                max_waiting: 1,
                timeout: Duration::from_secs(2),
            }),
            SystemTime::now() + Duration::from_secs(30),
            Arc::clone(&scope),
            ClientApiKeyId::new("key_xai_selector").expect("key"),
        );
        use futures::FutureExt;
        if succeeds {
            fixture
                .coordinator
                .denied
                .lock()
                .unwrap()
                .insert(allowed.clone());
        }
        let mut pending = fixture.selector.select(request);
        if succeeds {
            assert!(pending.as_mut().now_or_never().is_none());
            fixture.coordinator.denied.lock().unwrap().clear();
        }
        let result = pending.await;
        if succeeds {
            assert_eq!(
                result.expect("select allowed account").account_id(),
                &allowed
            );
        } else {
            assert!(matches!(
                result,
                Err(GrokSessionSelectorError::NoEligibleSession)
            ));
        }
    }
    assert!(
        fixture
            .coordinator
            .requests
            .lock()
            .expect("leases")
            .iter()
            .all(|lease| lease.account_id() == &allowed)
    );
}

fn affinity_request(
    fixture: &SelectorFixture,
    mode: gateway_core::account::AccountAffinity,
    queue: bool,
) -> GrokSessionSelection {
    affinity_request_with_migration(fixture, mode, queue, true, Some("same-session"))
}

fn affinity_request_with_migration(
    fixture: &SelectorFixture,
    mode: gateway_core::account::AccountAffinity,
    queue: bool,
    migrate: bool,
    session: Option<&str>,
) -> GrokSessionSelection {
    use gateway_core::operation::{GenerateRequest, ProtocolPayload};
    let request = fixture.request(BTreeSet::new());
    let mut body = serde_json::json!({"model":"grok-4.5", "input":"hello"});
    if let Some(session) = session {
        body["prompt_cache_key"] = serde_json::json!(session);
    }
    let generate = GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object(
            gateway_protocol::openai::OPENAI_PROTOCOL,
            body.as_object().unwrap().clone(),
        )
        .unwrap(),
    );
    let encoded = provider_xai::GrokResponsesRequest::encode(
        &generate,
        "grok-4.5",
        request.client_api_key_id(),
    )
    .unwrap();
    GrokSessionSelection::new(
        request.upstream_model().clone(),
        BTreeSet::new(),
        None,
        request
            .account_selection_policy()
            .with_account_affinity(mode)
            .with_migrate_session_on_account_loss(migrate)
            .with_session_affinity_ttl(Duration::from_secs(7200))
            .with_queue(gateway_core::concurrency::ConcurrencyQueuePolicy {
                max_waiting: u32::from(queue),
                timeout: Duration::from_millis(20),
            }),
        SystemTime::now() + Duration::from_secs(2),
        request.account_scope().clone(),
        request.client_api_key_id().clone(),
    )
    .with_affinity(encoded.affinity().cloned())
}

#[tokio::test]
async fn round_robin_only_advances_for_a_new_assignment() {
    use gateway_core::account::AccountAffinity;

    let fixture = SelectorFixture::new(&["a", "b"]).await;
    let select = |session| {
        let request =
            fixture.request_with_policy(BTreeSet::new(), None, RotationStrategy::RoundRobin);
        let identity = affinity_request_with_migration(
            &fixture,
            AccountAffinity::Strict,
            false,
            true,
            Some(session),
        );
        fixture
            .selector
            .select(request.with_affinity(identity.affinity().cloned()))
    };
    let first = select("session-1").await.unwrap();
    let repeat = select("session-1").await.unwrap();
    assert_eq!(repeat.account_id(), first.account_id());
    let next = select("session-2").await.unwrap();
    assert_ne!(next.account_id(), first.account_id());
    let select_unbound = |required| {
        fixture.selector.select(fixture.request_with_policy(
            BTreeSet::new(),
            required,
            RotationStrategy::RoundRobin,
        ))
    };
    let pinned = select_unbound(Some(next.account_id().clone()))
        .await
        .unwrap();
    assert_eq!(pinned.account_id(), next.account_id());
    fixture
        .affinity
        .reject_next_claim
        .store(true, Ordering::SeqCst);
    let unbound = select_unbound(None).await.unwrap();
    assert_eq!(unbound.account_id(), first.account_id());
    let other = select_unbound(None).await.unwrap();
    assert_eq!(other.account_id(), next.account_id());
}

#[tokio::test]
async fn preferred_affinity_keeps_primary_binding_during_temporary_capacity_spillover() {
    use gateway_core::account::AccountAffinity;
    let fixture = SelectorFixture::new(&["affinity-a", "affinity-b"]).await;
    let primary = fixture
        .selector
        .select(affinity_request(
            &fixture,
            AccountAffinity::Preferred,
            false,
        ))
        .await
        .unwrap();
    let primary_id = primary.account_id().clone();
    fixture
        .coordinator
        .denied
        .lock()
        .unwrap()
        .insert(primary_id.clone());
    let overflow = fixture
        .selector
        .select(affinity_request(
            &fixture,
            AccountAffinity::Preferred,
            false,
        ))
        .await
        .unwrap();
    assert_ne!(overflow.account_id(), &primary_id);
    {
        let bindings = fixture.affinity.bindings.lock().unwrap();
        let (binding, ttl) = bindings.values().next().unwrap();
        assert_eq!(binding.account_id(), &primary_id);
        assert_eq!(*ttl, Duration::from_secs(7200));
    }
    fixture.coordinator.denied.lock().unwrap().clear();
    let recovered = fixture
        .selector
        .select(affinity_request(
            &fixture,
            AccountAffinity::Preferred,
            false,
        ))
        .await
        .unwrap();
    assert_eq!(recovered.account_id(), &primary_id);
}

#[tokio::test]
async fn strict_affinity_waits_for_busy_primary_instead_of_using_a_free_account() {
    use gateway_core::account::AccountAffinity;
    let fixture = SelectorFixture::new(&["affinity-a", "affinity-b"]).await;
    let primary = fixture
        .selector
        .select(affinity_request(&fixture, AccountAffinity::Strict, true))
        .await
        .unwrap();
    fixture
        .coordinator
        .denied
        .lock()
        .unwrap()
        .insert(primary.account_id().clone());
    let error = fixture
        .selector
        .select(affinity_request(&fixture, AccountAffinity::Strict, true))
        .await
        .err()
        .unwrap();
    assert!(matches!(
        error,
        GrokSessionSelectorError::QueueRejected(gateway_core::concurrency::QueueRejection::Timeout)
    ));
    assert_eq!(
        fixture
            .affinity
            .claims
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
}

#[tokio::test]
async fn strict_affinity_without_queue_rebinds_when_primary_is_busy() {
    use gateway_core::account::AccountAffinity;
    let fixture = SelectorFixture::new(&["affinity-a", "affinity-b"]).await;
    let first = fixture
        .selector
        .select(affinity_request(&fixture, AccountAffinity::Strict, false))
        .await
        .unwrap();
    fixture
        .coordinator
        .denied
        .lock()
        .unwrap()
        .insert(first.account_id().clone());
    let next = fixture
        .selector
        .select(affinity_request(&fixture, AccountAffinity::Strict, false))
        .await
        .unwrap();
    assert_ne!(first.account_id(), next.account_id());
    assert_eq!(
        fixture
            .affinity
            .bindings
            .lock()
            .unwrap()
            .values()
            .next()
            .unwrap()
            .0
            .account_id(),
        next.account_id()
    );
}

#[tokio::test]
async fn matching_opening_messages_do_not_prevent_reselection_after_account_loss() {
    use gateway_core::account::AccountAffinity::{Preferred, Strict};

    for mode in [Preferred, Strict] {
        let fixture = SelectorFixture::new(&["affinity-a", "affinity-b"]).await;
        let select = || {
            fixture.selector.select(affinity_request_with_migration(
                &fixture, mode, false, false, None,
            ))
        };
        let first = select().await.unwrap();
        let primary = first.account_id().clone();
        drop(first);
        assert_eq!(fixture.affinity.bindings.lock().unwrap().len(), 1);
        fixture.store.set_enabled(&primary, false).await.unwrap();
        let next = select().await.unwrap();
        let spare = next.account_id().clone();
        assert_ne!(spare, primary);
        drop(next);
        fixture.store.set_enabled(&primary, true).await.unwrap();
        assert_eq!(select().await.unwrap().account_id(), &spare);
    }
}

#[tokio::test]
async fn unavailable_primary_migrates_binding_and_conflicted_claim_retries() {
    use gateway_core::account::AccountAffinity;
    let fixture = SelectorFixture::new(&["affinity-a", "affinity-b"]).await;
    let first = fixture
        .selector
        .select(affinity_request(
            &fixture,
            AccountAffinity::Preferred,
            false,
        ))
        .await
        .unwrap();
    fixture
        .store
        .set_enabled(first.account_id(), false)
        .await
        .unwrap();
    let protected = affinity_request_with_migration(
        &fixture,
        AccountAffinity::Preferred,
        false,
        false,
        Some("same-session"),
    );
    assert!(matches!(
        fixture.selector.select(protected).await,
        Err(GrokSessionSelectorError::SessionMigrationBlocked)
    ));
    fixture
        .affinity
        .reject_next_claim
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let next = fixture
        .selector
        .select(affinity_request(
            &fixture,
            AccountAffinity::Preferred,
            false,
        ))
        .await
        .unwrap();
    assert_ne!(first.account_id(), next.account_id());
    assert_eq!(
        fixture
            .affinity
            .bindings
            .lock()
            .unwrap()
            .values()
            .next()
            .unwrap()
            .0
            .account_id(),
        next.account_id()
    );
    assert_eq!(
        fixture
            .affinity
            .claims
            .load(std::sync::atomic::Ordering::SeqCst),
        3
    );
}
