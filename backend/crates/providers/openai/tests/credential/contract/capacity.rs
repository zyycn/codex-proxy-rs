//! 验证 OpenAI 选号容量、亲和排队与硬性不可用后的切换

use futures::{FutureExt, future::BoxFuture};
use gateway_core::account::AccountRuntimeSignals;
use gateway_core::concurrency::{ConcurrencyQueuePolicy, QueueRejection};
use gateway_core::engine::policy::{
    AccountScheduleDecision, AccountScheduleInput, AccountScheduleRule, ModelRouteDecision,
    ModelRouteInput, RequestPolicyContext, RequestPolicyFault, RequestPolicyPlan,
};
use gateway_core::provider_ports::{
    ProviderConcurrencyPool, ProviderLeaseAcquisition, ProviderLeaseGuard, ProviderLeasePort,
    ProviderLeaseRequest, ProviderSchedulingState, ProviderStoreError,
};
use gateway_core::routing::extensions::{ExtensionSetId, ExtensionSetLease, ExtensionSetReference};

use super::*;

fn busy_signal(in_flight: u32) -> AccountRuntimeSignals {
    AccountRuntimeSignals {
        in_flight,
        recent_requests: 0,
        last_started_at: None,
        quota_reset_at: None,
        shift_usage: None,
        quota_reset_windows: None,
        quota_remaining_rank: None,
        cooldown: None,
        failure_rate_basis_points: None,
        first_output_latency_ms: None,
    }
}

async fn bind_first(affinity: &MemorySessionAffinity) -> ProviderSessionAffinityKey {
    let key = ProviderSessionAffinityKey::try_new("capacity-session").unwrap();
    affinity
        .bind(
            &ProviderKind::new("openai").unwrap(),
            &key,
            &ProviderAccountId::new("acct_first").unwrap(),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    key
}

fn capacity_attempt(
    policy: AccountSelectionPolicy,
    request_policy: Option<RequestPolicyContext>,
) -> AttemptContext {
    AttemptContext::new(
        RequestAttemptContext::new(
            ModelRequestId::new("req_capacity_contract").unwrap(),
            ClientApiKeyId::new("key_codex_contract").unwrap(),
        )
        .with_request_policy(request_policy),
        NonZeroU32::new(1).unwrap(),
        SystemTime::now() + Duration::from_secs(5),
        policy.with_account_affinity(gateway_core::account::AccountAffinity::Strict),
        AccountAttemptContext::new(BTreeSet::new(), None, None)
            .with_account_scope(contract_account_scope()),
        None,
        CancellationToken::new(),
    )
}

#[test]
fn saturated_snapshot_is_capacity_unavailable_even_with_exhausted_accounts() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_first", "test-first");
    create_account(&store, "acct_second", "test-second");
    let exhausted = block_on(store.get_account(&ProviderAccountId::new("acct_second").unwrap()))
        .unwrap()
        .unwrap();
    persist_quota_exhaustion(&store, &exhausted, None);
    let leases = Arc::new(TestLeaseCoordinator::default());
    leases.signals.lock().unwrap().insert(
        ProviderAccountId::new("acct_first").unwrap(),
        busy_signal(u32::MAX),
    );
    let selector = selector(&store, leases.clone());
    let request_attempt = capacity_attempt(
        AccountSelectionPolicy::new(RotationStrategy::Smart, NonZeroU32::new(2).unwrap()),
        None,
    );
    let url = Url::parse(OFFICIAL_CODEX_BASE_URL).unwrap();
    let error = block_on(selector.select(&SelectCodexCredential {
        protocol: gateway_protocol::openai::OPENAI_PROTOCOL,
        upstream_model: "gpt-5.4",
        request_url: &url,
        attempt: &request_attempt,
        session_affinity_key: None,
    }))
    .unwrap_err();
    assert!(
        matches!(error, CredentialSelectionError::CapacityUnavailable { .. }),
        "{error:?}"
    );
    assert!(leases.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn recent_start_preserves_affinity_without_waiting() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_first", "test-first");
    create_account(&store, "acct_second", "test-second");
    let leases = Arc::new(TestLeaseCoordinator::default());
    let first = ProviderAccountId::new("acct_first").unwrap();
    let mut signals = busy_signal(1);
    signals.last_started_at = Some(SystemTime::now() + Duration::from_secs(30));
    leases
        .signals
        .lock()
        .unwrap()
        .insert(first.clone(), signals);
    let affinity = Arc::new(MemorySessionAffinity::default());
    let key = bind_first(&affinity).await;
    let selector = selector_with_affinity(&store, leases, affinity);
    let request_attempt = queued_attempt(Duration::from_secs(2));
    let url = Url::parse(OFFICIAL_CODEX_BASE_URL).unwrap();
    let request = SelectCodexCredential {
        protocol: gateway_protocol::openai::OPENAI_PROTOCOL,
        upstream_model: "gpt-5.4",
        request_url: &url,
        attempt: &request_attempt,
        session_affinity_key: Some(&key),
    };
    let selected = selector
        .select(&request)
        .now_or_never()
        .expect("no capacity wait")
        .unwrap();
    assert_eq!(selected.account_id(), &first);
    assert!(selected.affinity_hit());
    assert_eq!(selected.escape_reason(), None);
}

#[tokio::test]
async fn affinity_queue_waits_for_the_original_account_for_local_capacity_blockers() {
    for blocker in ["lease", "concurrency"] {
        let store = Arc::new(MemoryAccountStore::default());
        create_account(&store, "acct_first", "test-first");
        create_account(&store, "acct_second", "test-second");
        let leases = Arc::new(TestLeaseCoordinator::default());
        let first = ProviderAccountId::new("acct_first").unwrap();
        if blocker == "lease" {
            leases.busy_accounts.lock().unwrap().insert(first.clone());
        } else {
            leases
                .signals
                .lock()
                .unwrap()
                .insert(first.clone(), busy_signal(2));
        }
        let affinity = Arc::new(MemorySessionAffinity::default());
        let key = bind_first(&affinity).await;
        let selector = selector_with_affinity(&store, leases.clone(), affinity.clone());
        let request_attempt = capacity_attempt(
            AccountSelectionPolicy::new(RotationStrategy::Smart, NonZeroU32::new(2).unwrap())
                .with_queue(ConcurrencyQueuePolicy {
                    max_waiting: 1,
                    timeout: Duration::from_secs(2),
                }),
            None,
        );
        let url = Url::parse(OFFICIAL_CODEX_BASE_URL).unwrap();
        let request = SelectCodexCredential {
            protocol: gateway_protocol::openai::OPENAI_PROTOCOL,
            upstream_model: "gpt-5.4",
            request_url: &url,
            attempt: &request_attempt,
            session_affinity_key: Some(&key),
        };
        let mut pending = Box::pin(selector.select(&request));
        assert!(
            pending.as_mut().now_or_never().is_none(),
            "blocker={blocker}"
        );
        leases.signals.lock().unwrap().clear();
        leases.busy_accounts.lock().unwrap().clear();
        let selected = pending.await.unwrap();
        assert_eq!(selected.account_id(), &first);
        assert!(selected.affinity_hit());
        assert_eq!(selected.escape_reason(), None);
        assert!(!selected.account_switch());
        assert!(
            leases
                .requests
                .lock()
                .unwrap()
                .iter()
                .all(|request| request.account_id() == &first)
        );
    }
}

#[tokio::test]
async fn affinity_queue_full_and_timeout_preserve_binding_despite_free_fallback() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_first", "test-first");
    create_account(&store, "acct_second", "test-second");
    let first = ProviderAccountId::new("acct_first").unwrap();
    let leases = Arc::new(TestLeaseCoordinator::default());
    leases.busy_accounts.lock().unwrap().insert(first.clone());
    let affinity = Arc::new(MemorySessionAffinity::default());
    let key = bind_first(&affinity).await;
    let selector = selector_with_affinity(&store, leases.clone(), affinity.clone());
    let head_attempt = queued_attempt(Duration::from_secs(2));
    let next_attempt = queued_attempt(Duration::from_secs(2));
    let url = Url::parse(OFFICIAL_CODEX_BASE_URL).unwrap();
    let request = SelectCodexCredential {
        protocol: gateway_protocol::openai::OPENAI_PROTOCOL,
        upstream_model: "gpt-5.4",
        request_url: &url,
        attempt: &head_attempt,
        session_affinity_key: Some(&key),
    };
    let mut head = Box::pin(selector.select(&request));
    assert!(head.as_mut().now_or_never().is_none());
    // 槽位已空，但新请求不能越过旧等待者，也不能转而抢占另一账号
    leases.busy_accounts.lock().unwrap().clear();
    let rejected = selector
        .select(&SelectCodexCredential {
            protocol: gateway_protocol::openai::OPENAI_PROTOCOL,
            attempt: &next_attempt,
            ..request
        })
        .await
        .unwrap_err();
    assert!(matches!(
        rejected,
        CredentialSelectionError::QueueRejected(QueueRejection::Full)
    ));
    drop(head);

    leases.busy_accounts.lock().unwrap().insert(first.clone());
    let timeout_attempt = queued_attempt(Duration::from_millis(20));
    let timeout = selector
        .select(&SelectCodexCredential {
            protocol: gateway_protocol::openai::OPENAI_PROTOCOL,
            attempt: &timeout_attempt,
            ..request
        })
        .await
        .unwrap_err();
    assert!(matches!(
        timeout,
        CredentialSelectionError::QueueRejected(QueueRejection::Timeout)
    ));
    assert_eq!(
        affinity
            .load(&ProviderKind::new("openai").unwrap(), &key)
            .await
            .unwrap(),
        Some(first.clone())
    );
    leases.busy_accounts.lock().unwrap().clear();
    let selected = selector
        .select(&SelectCodexCredential {
            protocol: gateway_protocol::openai::OPENAI_PROTOCOL,
            attempt: &next_attempt,
            ..request
        })
        .await
        .unwrap();
    assert_eq!(selected.account_id(), &first);
    assert!(
        leases
            .requests
            .lock()
            .unwrap()
            .iter()
            .all(|request| request.account_id() == &first)
    );
}

#[tokio::test]
async fn affinity_queue_rechecks_hard_unavailability_before_switching_accounts() {
    for quota_exhausted in [false, true] {
        let store = Arc::new(MemoryAccountStore::default());
        create_account(&store, "acct_first", "test-first");
        create_account(&store, "acct_second", "test-second");
        let first = ProviderAccountId::new("acct_first").unwrap();
        let leases = Arc::new(TestLeaseCoordinator::default());
        leases.busy_accounts.lock().unwrap().insert(first.clone());
        let affinity = Arc::new(MemorySessionAffinity::default());
        let key = bind_first(&affinity).await;
        let selector = selector_with_affinity(&store, leases, affinity);
        let request_attempt = queued_attempt(Duration::from_secs(2));
        let url = Url::parse(OFFICIAL_CODEX_BASE_URL).unwrap();
        let request = SelectCodexCredential {
            protocol: gateway_protocol::openai::OPENAI_PROTOCOL,
            upstream_model: "gpt-5.4",
            request_url: &url,
            attempt: &request_attempt,
            session_affinity_key: Some(&key),
        };
        let mut pending = Box::pin(selector.select(&request));
        assert!(pending.as_mut().now_or_never().is_none());
        let account = store.get_account(&first).await.unwrap().unwrap();
        if quota_exhausted {
            persist_quota_exhaustion(&store, &account, None);
        } else {
            persist_credential_state(&store, &account, CredentialState::Expired);
        }
        let selected = pending.await.unwrap();
        assert_eq!(selected.account_id().as_str(), "acct_second");
        assert!(selected.account_switch());
    }
}

#[tokio::test]
async fn queue_enabled_without_affinity_still_uses_a_free_account() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_first", "test-first");
    create_account(&store, "acct_second", "test-second");
    let leases = Arc::new(TestLeaseCoordinator::default());
    leases.signals.lock().unwrap().insert(
        ProviderAccountId::new("acct_first").unwrap(),
        busy_signal(2),
    );
    let selector = selector(&store, leases);
    let request_attempt = queued_attempt(Duration::from_secs(2));
    let url = Url::parse(OFFICIAL_CODEX_BASE_URL).unwrap();
    let selected = selector
        .select(&SelectCodexCredential {
            protocol: gateway_protocol::openai::OPENAI_PROTOCOL,
            upstream_model: "gpt-5.4",
            request_url: &url,
            attempt: &request_attempt,
            session_affinity_key: None,
        })
        .await
        .unwrap();
    assert_eq!(selected.account_id().as_str(), "acct_second");
}

#[derive(Debug)]
enum Scheduler {
    Fixed(AccountScheduleDecision),
    Once(std::sync::Mutex<Option<AccountScheduleDecision>>),
}

impl RequestPolicyPlan for Scheduler {
    fn route_model(
        &self,
        _: ModelRouteInput,
    ) -> BoxFuture<'static, Result<ModelRouteDecision, RequestPolicyFault>> {
        Box::pin(async { Ok(ModelRouteDecision::Unhandled) })
    }

    fn schedule_account(
        &self,
        _: AccountScheduleInput,
    ) -> BoxFuture<'static, Result<AccountScheduleDecision, RequestPolicyFault>> {
        let decision = match self {
            Self::Fixed(decision) => decision.clone(),
            Self::Once(decision) => decision
                .lock()
                .unwrap()
                .take()
                .unwrap_or(AccountScheduleDecision::Delegate { rules: vec![] }),
        };
        Box::pin(async move { Ok(decision) })
    }
}

struct ExtensionLease;

impl ExtensionSetLease for ExtensionLease {
    fn is_ready(&self) -> bool {
        true
    }
}

#[tokio::test]
async fn affinity_wait_respects_explicit_policy_choices_but_not_delegated_fallbacks() {
    for explicit in [false, true] {
        let store = Arc::new(MemoryAccountStore::default());
        create_account(&store, "acct_first", "test-first");
        create_account(&store, "acct_second", "test-second");
        let leases = Arc::new(TestLeaseCoordinator::default());
        leases.signals.lock().unwrap().insert(
            ProviderAccountId::new("acct_first").unwrap(),
            busy_signal(2),
        );
        let affinity = Arc::new(MemorySessionAffinity::default());
        let key = bind_first(&affinity).await;
        let selector = selector_with_affinity(&store, leases.clone(), affinity);
        let request_attempt = capacity_attempt(
            account_policy().with_queue(ConcurrencyQueuePolicy {
                max_waiting: 1,
                timeout: Duration::from_secs(2),
            }),
            Some(scheduling_policy(Scheduler::Fixed(if explicit {
                AccountScheduleDecision::Pick(ProviderAccountId::new("acct_second").unwrap())
            } else {
                AccountScheduleDecision::Delegate { rules: vec![] }
            }))),
        );
        let url = Url::parse(OFFICIAL_CODEX_BASE_URL).unwrap();
        let request = SelectCodexCredential {
            protocol: gateway_protocol::openai::OPENAI_PROTOCOL,
            upstream_model: "gpt-5.4",
            request_url: &url,
            attempt: &request_attempt,
            session_affinity_key: Some(&key),
        };
        let mut pending = Box::pin(selector.select(&request));
        if explicit {
            let selected = pending.as_mut().now_or_never().unwrap().unwrap();
            assert_eq!(selected.account_id().as_str(), "acct_second");
        } else {
            assert!(pending.as_mut().now_or_never().is_none());
            leases.signals.lock().unwrap().clear();
            let selected = pending.await.unwrap();
            assert_eq!(selected.account_id().as_str(), "acct_first");
        }
    }
}

fn filtered_policy(ids: &[&str]) -> RequestPolicyContext {
    scheduling_policy(Scheduler::Fixed(AccountScheduleDecision::Delegate {
        rules: ids
            .iter()
            .map(|id| AccountScheduleRule::Exclude {
                account_id: ProviderAccountId::new(*id).unwrap(),
            })
            .collect(),
    }))
}

fn delay_decision(delays: &[(&str, u32)]) -> AccountScheduleDecision {
    AccountScheduleDecision::Delegate {
        rules: delays
            .iter()
            .map(|(id, ms)| AccountScheduleRule::Delay {
                account_id: ProviderAccountId::new(*id).unwrap(),
                delay_ms: NonZeroU32::new(*ms).unwrap(),
            })
            .collect(),
    }
}

fn scheduling_policy(scheduler: Scheduler) -> RequestPolicyContext {
    RequestPolicyContext::new(
        Arc::new(scheduler),
        ExtensionSetReference::new(
            ExtensionSetId::new("scheduler-test".into()).unwrap(),
            Arc::new(ExtensionLease),
        ),
        ModelRequestId::new("req_capacity_contract").unwrap(),
        ClientApiKeyId::new("key_codex_contract").unwrap(),
        vec![],
    )
}

#[tokio::test]
async fn mixed_rules_skip_excluded_and_delayed_accounts_before_the_first_lease() {
    let store = Arc::new(MemoryAccountStore::default());
    for id in ["acct_first", "acct_second", "acct_fallback"] {
        create_account(&store, id, id);
    }
    store.set_scheduling("acct_second", None, AccountWeight::new(100).unwrap());
    let leases = Arc::new(TestLeaseCoordinator::default());
    let affinity = Arc::new(MemorySessionAffinity::default());
    let key = bind_first(&affinity).await;
    let selector = selector_with_affinity(&store, leases.clone(), affinity);
    let policy = scheduling_policy(Scheduler::Fixed(AccountScheduleDecision::Delegate {
        rules: vec![
            AccountScheduleRule::Exclude {
                account_id: ProviderAccountId::new("acct_first").unwrap(),
            },
            AccountScheduleRule::Delay {
                account_id: ProviderAccountId::new("acct_second").unwrap(),
                delay_ms: NonZeroU32::new(250).unwrap(),
            },
        ],
    }));
    let attempt = capacity_attempt(account_policy(), Some(policy));
    let selected = selector
        .select(&SelectCodexCredential {
            protocol: gateway_protocol::openai::OPENAI_PROTOCOL,
            upstream_model: "gpt-5.4",
            request_url: &Url::parse(OFFICIAL_CODEX_BASE_URL).unwrap(),
            attempt: &attempt,
            session_affinity_key: Some(&key),
        })
        .now_or_never()
        .expect("the remaining account is immediately available")
        .unwrap();
    assert_eq!(selected.account_id().as_str(), "acct_fallback");
    let requests = leases.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].account_id(), selected.account_id());
    // 延迟账号仍保留在容量观测范围内，只有实际准入计入在途请求
    let capacity = selected.capacity_snapshot().unwrap();
    assert_eq!((capacity.used_slots(), capacity.total_slots()), (1, 4));
}

#[tokio::test]
async fn delayed_delegation_waits_for_the_first_ready_account_or_the_strict_owner() {
    for strict in [false, true] {
        let store = Arc::new(MemoryAccountStore::default());
        create_account(&store, "acct_first", "test-first");
        create_account(&store, "acct_second", "test-second");
        let leases = Arc::new(TestLeaseCoordinator::default());
        let affinity = Arc::new(MemorySessionAffinity::default());
        let key = bind_first(&affinity).await;
        let selector = selector_with_affinity(&store, leases.clone(), affinity);
        let delay = if strict {
            delay_decision(&[("acct_first", 30)])
        } else {
            delay_decision(&[("acct_first", 5000), ("acct_second", 30)])
        };
        let attempt = capacity_attempt(
            account_policy().with_queue(ConcurrencyQueuePolicy {
                max_waiting: 1,
                timeout: Duration::from_secs(2),
            }),
            Some(scheduling_policy(Scheduler::Once(Some(delay).into()))),
        );
        let url = Url::parse(OFFICIAL_CODEX_BASE_URL).unwrap();
        let request = SelectCodexCredential {
            protocol: gateway_protocol::openai::OPENAI_PROTOCOL,
            upstream_model: "gpt-5.4",
            request_url: &url,
            attempt: &attempt,
            session_affinity_key: strict.then_some(&key),
        };
        let started = std::time::Instant::now();
        let mut pending = Box::pin(selector.select(&request));
        assert!(pending.as_mut().now_or_never().is_none());
        assert!(leases.requests.lock().unwrap().is_empty());
        let selected = pending.await.unwrap();
        assert!(started.elapsed() >= Duration::from_millis(30));
        assert_eq!(
            selected.account_id().as_str(),
            if strict { "acct_first" } else { "acct_second" }
        );
        assert_eq!(leases.requests.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn policy_delay_respects_queue_limits_and_cancellation_without_attempting_a_lease() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_first", "test-first");
    let leases = Arc::new(TestLeaseCoordinator::default());
    let selector = selector(&store, leases.clone());
    let url = Url::parse(OFFICIAL_CODEX_BASE_URL).unwrap();
    let attempt = |max_waiting, timeout| {
        capacity_attempt(
            account_policy().with_queue(ConcurrencyQueuePolicy {
                max_waiting,
                timeout,
            }),
            Some(scheduling_policy(Scheduler::Fixed(delay_decision(&[(
                "acct_first",
                10,
            )])))),
        )
    };
    let disabled = attempt(0, Duration::ZERO);
    let request = SelectCodexCredential {
        protocol: gateway_protocol::openai::OPENAI_PROTOCOL,
        upstream_model: "gpt-5.4",
        request_url: &url,
        attempt: &disabled,
        session_affinity_key: None,
    };
    assert!(matches!(
        selector.select(&request).await,
        Err(CredentialSelectionError::CapacityUnavailable { .. })
    ));
    let head = attempt(1, Duration::from_secs(2));
    let queued = SelectCodexCredential {
        attempt: &head,
        ..request
    };
    let mut pending = Box::pin(selector.select(&queued));
    assert!(pending.as_mut().now_or_never().is_none());
    let account = ProviderAccountId::new("acct_first").unwrap();
    assert!(leases.waiting.has_waiters(&account));
    let next = attempt(1, Duration::from_millis(20));
    let next_request = SelectCodexCredential {
        attempt: &next,
        ..request
    };
    assert!(matches!(
        selector.select(&next_request).await,
        Err(CredentialSelectionError::QueueRejected(
            QueueRejection::Full
        ))
    ));
    head.cancellation().cancel();
    assert!(matches!(
        pending.await,
        Err(CredentialSelectionError::Cancelled)
    ));
    assert!(!leases.waiting.has_waiters(&account));
    // 插件每次重新要求延迟，队列仍按首次入队的时限结束
    let timeout = attempt(1, Duration::from_millis(80));
    assert!(matches!(
        selector
            .select(&SelectCodexCredential {
                attempt: &timeout,
                ..request
            })
            .await,
        Err(CredentialSelectionError::QueueRejected(
            QueueRejection::Timeout
        ))
    ));
    assert!(!leases.waiting.has_waiters(&account));
    assert!(leases.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn filtering_affinity_covers_native_reselection_and_lease_contention() {
    for blocker in ["none", "concurrency", "lease"] {
        let store = Arc::new(MemoryAccountStore::default());
        for id in ["acct_first", "acct_second", "acct_fallback"] {
            create_account(&store, id, id);
        }
        store.set_scheduling("acct_second", None, AccountWeight::new(100).unwrap());
        store.set_scheduling("acct_fallback", None, AccountWeight::new(10).unwrap());
        let first = ProviderAccountId::new("acct_first").unwrap();
        let second = ProviderAccountId::new("acct_second").unwrap();
        let leases = Arc::new(TestLeaseCoordinator::default());
        if blocker == "concurrency" {
            leases
                .signals
                .lock()
                .unwrap()
                .insert(first.clone(), busy_signal(2));
        } else if blocker == "lease" {
            leases.busy_accounts.lock().unwrap().insert(second.clone());
        }
        let affinity = Arc::new(MemorySessionAffinity::default());
        let key = bind_first(&affinity).await;
        let selector = selector_with_affinity(&store, leases.clone(), affinity);
        let request_attempt = capacity_attempt(
            account_policy().with_queue(ConcurrencyQueuePolicy {
                max_waiting: 1,
                timeout: Duration::from_secs(2),
            }),
            Some(filtered_policy(&["acct_first"])),
        );
        let url = Url::parse(OFFICIAL_CODEX_BASE_URL).unwrap();
        let selected = selector
            .select(&SelectCodexCredential {
                protocol: gateway_protocol::openai::OPENAI_PROTOCOL,
                upstream_model: "gpt-5.4",
                request_url: &url,
                attempt: &request_attempt,
                session_affinity_key: Some(&key),
            })
            .await
            .unwrap();
        assert_eq!(
            selected.account_id().as_str(),
            if blocker == "lease" {
                "acct_fallback"
            } else {
                "acct_second"
            },
            "{blocker}"
        );
        assert!(
            leases
                .requests
                .lock()
                .unwrap()
                .iter()
                .all(|request| request.account_id() != &first)
        );
        assert!(
            block_on(store.get_account(&first))
                .unwrap()
                .unwrap()
                .enabled()
        );
    }
}

#[tokio::test]
async fn filtered_waiting_never_leases_excluded_affinity_and_next_request_can_recover() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_first", "test-first");
    create_account(&store, "acct_second", "test-second");
    store.set_scheduling("acct_first", None, AccountWeight::new(100).unwrap());
    store.set_scheduling("acct_second", None, AccountWeight::new(10).unwrap());
    let first = ProviderAccountId::new("acct_first").unwrap();
    let second = ProviderAccountId::new("acct_second").unwrap();
    let leases = Arc::new(TestLeaseCoordinator::default());
    leases
        .signals
        .lock()
        .unwrap()
        .insert(second.clone(), busy_signal(2));
    let affinity = Arc::new(MemorySessionAffinity::default());
    let key = bind_first(&affinity).await;
    let selector = selector_with_affinity(&store, leases.clone(), affinity);
    let policy = account_policy().with_queue(ConcurrencyQueuePolicy {
        max_waiting: 1,
        timeout: Duration::from_secs(2),
    });
    let filtered = capacity_attempt(policy, Some(filtered_policy(&["acct_first"])));
    let url = Url::parse(OFFICIAL_CODEX_BASE_URL).unwrap();
    let request = SelectCodexCredential {
        protocol: gateway_protocol::openai::OPENAI_PROTOCOL,
        upstream_model: "gpt-5.4",
        request_url: &url,
        attempt: &filtered,
        session_affinity_key: Some(&key),
    };
    let mut pending = Box::pin(selector.select(&request));
    assert!(pending.as_mut().now_or_never().is_none());
    assert!(leases.requests.lock().unwrap().is_empty());
    leases.signals.lock().unwrap().clear();
    let selected = pending.await.unwrap();
    assert_eq!(selected.account_id(), &second);
    drop(selected);
    let recovered = capacity_attempt(policy, Some(filtered_policy(&[])));
    let selected = selector
        .select(&SelectCodexCredential {
            protocol: gateway_protocol::openai::OPENAI_PROTOCOL,
            attempt: &recovered,
            ..request
        })
        .await
        .unwrap();
    // 当前会话保留已迁移的亲和，新会话可以重新选到恢复后的高权重账号
    assert_eq!(selected.account_id(), &second);
    drop(selected);
    let selected = selector
        .select(&SelectCodexCredential {
            protocol: gateway_protocol::openai::OPENAI_PROTOCOL,
            attempt: &recovered,
            session_affinity_key: None,
            ..request
        })
        .await
        .unwrap();
    assert_eq!(selected.account_id(), &first);
}

#[tokio::test]
async fn all_filtered_is_terminal_before_queue_or_lease_even_for_native_pins() {
    for pinned in [false, true] {
        let store = Arc::new(MemoryAccountStore::default());
        create_account(&store, "acct_first", "test-first");
        create_account(&store, "acct_second", "test-second");
        let first = ProviderAccountId::new("acct_first").unwrap();
        let leases = Arc::new(TestLeaseCoordinator::default());
        leases
            .signals
            .lock()
            .unwrap()
            .insert(first.clone(), busy_signal(2));
        leases.signals.lock().unwrap().insert(
            ProviderAccountId::new("acct_second").unwrap(),
            busy_signal(2),
        );
        let selector = selector(&store, leases.clone());
        let policy = filtered_policy(if pinned {
            &["acct_first"]
        } else {
            &["acct_first", "acct_second"]
        });
        let request_attempt = AttemptContext::new(
            RequestAttemptContext::new(
                ModelRequestId::new("req_capacity_contract").unwrap(),
                ClientApiKeyId::new("key_codex_contract").unwrap(),
            )
            .with_request_policy(Some(policy)),
            NonZeroU32::MIN,
            SystemTime::now() + Duration::from_secs(5),
            account_policy().with_queue(ConcurrencyQueuePolicy {
                max_waiting: 1,
                timeout: Duration::from_secs(2),
            }),
            AccountAttemptContext::new(BTreeSet::new(), None, None)
                .with_account_scope(contract_account_scope()),
            pinned.then(|| {
                ContinuationBinding::Pinned(NativeContinuationPin::new(
                    PreviousResponseId::new("client_response"),
                    PreviousResponseId::new("upstream_response"),
                    ClientApiKeyId::new("key_codex_contract").unwrap(),
                    ProviderKind::new("openai").unwrap(),
                    first,
                ))
            }),
            CancellationToken::new(),
        );
        let url = Url::parse(OFFICIAL_CODEX_BASE_URL).unwrap();
        let result = selector
            .select(&SelectCodexCredential {
                protocol: gateway_protocol::openai::OPENAI_PROTOCOL,
                upstream_model: "gpt-5.4",
                request_url: &url,
                attempt: &request_attempt,
                session_affinity_key: None,
            })
            .now_or_never()
            .expect("filter rejection must not wait");
        assert!(
            matches!(result, Err(CredentialSelectionError::PolicyFiltered)),
            "{result:?}"
        );
        assert!(leases.requests.lock().unwrap().is_empty());
    }
}

struct ClaimLeases {
    slots: Arc<tokio::sync::Semaphore>,
    events: Arc<std::sync::Mutex<Vec<&'static str>>>,
}

impl ClaimLeases {
    fn new(capacity: usize) -> Self {
        Self {
            slots: Arc::new(tokio::sync::Semaphore::new(capacity)),
            events: Arc::default(),
        }
    }
}

struct ClaimGuard {
    _permit: tokio::sync::OwnedSemaphorePermit,
    events: Arc<std::sync::Mutex<Vec<&'static str>>>,
}

impl ProviderLeaseGuard for ClaimGuard {
    fn release(self: Box<Self>) -> BoxFuture<'static, Result<(), ProviderStoreError>> {
        Box::pin(async move {
            // 只记录显式释放，验证认领冲突后先释放再重选
            self.events.lock().unwrap().push("release");
            Ok(())
        })
    }
}

impl ProviderLeasePort for ClaimLeases {
    fn load_state<'a>(
        &'a self,
        _: &'a ClientApiKeyId,
        _: &'a ProviderKind,
        _: &'a [ProviderAccountId],
        _: ProviderConcurrencyPool,
    ) -> BoxFuture<'a, Result<ProviderSchedulingState, ProviderStoreError>> {
        Box::pin(async move {
            self.events.lock().unwrap().push("read");
            Ok(ProviderSchedulingState::new(BTreeMap::new(), 0))
        })
    }

    fn try_acquire(
        &self,
        _: ProviderLeaseRequest,
    ) -> BoxFuture<'_, Result<ProviderLeaseAcquisition, ProviderStoreError>> {
        Box::pin(async move {
            let Ok(permit) = self.slots.clone().try_acquire_owned() else {
                return Ok(ProviderLeaseAcquisition::Busy { retry_after: None });
            };
            self.events.lock().unwrap().push("acquire");
            Ok(ProviderLeaseAcquisition::Acquired(Box::new(ClaimGuard {
                _permit: permit,
                events: self.events.clone(),
            })))
        })
    }
}

#[tokio::test]
async fn round_robin_counts_concurrent_first_requests_as_one_session() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_first", "test-first");
    create_account(&store, "acct_second", "test-second");
    let leases = Arc::new(ClaimLeases::new(2));
    let affinity = Arc::new(MemorySessionAffinity::with_initial_claim_barrier(2));
    let selector = selector_with_affinity(&store, leases.clone(), affinity.clone());
    let url = Url::parse(OFFICIAL_CODEX_BASE_URL).unwrap();
    let mut winners = Vec::new();
    for key in ["session-1", "session-2"] {
        let (a, b) = tokio::join!(biased;
            select_strict_round_robin_session(&selector, &url, key),
            select_strict_round_robin_session(&selector, &url, key),
        );
        assert_eq!(a, b);
        assert_eq!(
            *leases.events.lock().unwrap(),
            [
                "read", "acquire", "read", "acquire", "release", "read", "acquire"
            ]
        );
        leases.events.lock().unwrap().clear();
        winners.push(a);
    }
    assert_eq!(affinity.binding_count(), 2);
    assert_ne!(winners[0], winners[1]);
}

#[tokio::test(start_paused = true)]
async fn cancelled_or_timed_out_session_claim_returns_the_only_lease() {
    for cancel in [true, false] {
        let store = Arc::new(MemoryAccountStore::default());
        create_account(&store, "acct_first", "test-first");
        let leases = Arc::new(ClaimLeases::new(1));
        let affinity = Arc::new(MemorySessionAffinity::with_initial_claim_barrier(2));
        let selector = selector_with_affinity(&store, leases.clone(), affinity.clone());
        let url = Url::parse(OFFICIAL_CODEX_BASE_URL).unwrap();
        let key = ProviderSessionAffinityKey::try_new("pending-claim").unwrap();
        let context = round_robin_attempt();
        let request = SelectCodexCredential {
            protocol: gateway_protocol::openai::OPENAI_PROTOCOL,
            upstream_model: "gpt-5.4",
            request_url: &url,
            attempt: &context,
            session_affinity_key: Some(&key),
        };
        let mut pending = Box::pin(selector.select(&request));
        assert!(pending.as_mut().now_or_never().is_none());
        assert_eq!(leases.slots.available_permits(), 0);
        if cancel {
            context.cancellation().cancel();
            assert!(matches!(
                pending.await,
                Err(CredentialSelectionError::Cancelled)
            ));
        } else {
            assert!(matches!(
                pending.await,
                Err(CredentialSelectionError::SessionBound(error))
                    if matches!(*error, CredentialSelectionError::Store(_))
            ));
        }
        assert_eq!(affinity.binding_count(), 0);
        let next = round_robin_attempt();
        let selected = selector
            .select(&SelectCodexCredential {
                attempt: &next,
                session_affinity_key: None,
                ..request
            })
            .await
            .expect("capacity returned after the failed claim");
        assert_eq!(selected.account_id().as_str(), "acct_first");
    }
}

#[tokio::test]
async fn busy_leases_do_not_consume_the_next_round_robin_assignment() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_first", "test-first");
    create_account(&store, "acct_second", "test-second");
    let leases = Arc::new(TestLeaseCoordinator::default());
    let selector = selector(&store, leases.clone());
    let url = Url::parse(OFFICIAL_CODEX_BASE_URL).unwrap();
    let attempt = round_robin_attempt();
    let key = ProviderSessionAffinityKey::try_new("busy-session").unwrap();
    *leases.busy.lock().unwrap() = true;
    let result = selector
        .select(&SelectCodexCredential {
            protocol: gateway_protocol::openai::OPENAI_PROTOCOL,
            upstream_model: "gpt-5.4",
            request_url: &url,
            attempt: &attempt,
            session_affinity_key: Some(&key),
        })
        .await;
    assert!(
        matches!(
            result,
            Err(CredentialSelectionError::CapacityUnavailable { .. })
        ),
        "{result:?}"
    );
    *leases.busy.lock().unwrap() = false;
    assert_eq!(
        select_strict_round_robin_session(&selector, &url, "available").await,
        "acct_first"
    );
}

#[tokio::test]
async fn round_robin_counts_delegated_assignments_and_skips_explicit_picks() {
    for (rules, third) in [
        (vec![], "acct_second"),
        (
            vec![AccountScheduleRule::Exclude {
                account_id: ProviderAccountId::new("acct_second").unwrap(),
            }],
            "acct_fallback",
        ),
    ] {
        let store = Arc::new(MemoryAccountStore::default());
        for id in ["acct_first", "acct_second", "acct_fallback"] {
            create_account(&store, id, id);
        }
        let selector = selector(&store, Arc::new(TestLeaseCoordinator::default()));
        let attempt_for = |decision| {
            capacity_attempt(
                AccountSelectionPolicy::new(
                    RotationStrategy::RoundRobin,
                    NonZeroU32::new(2).unwrap(),
                ),
                Some(scheduling_policy(Scheduler::Fixed(decision))),
            )
        };
        let url = Url::parse(OFFICIAL_CODEX_BASE_URL).unwrap();
        let picked = attempt_for(AccountScheduleDecision::Pick(
            ProviderAccountId::new("acct_second").unwrap(),
        ));
        let delegated = attempt_for(AccountScheduleDecision::Delegate { rules });
        let mut actual = Vec::new();
        for (session, attempt) in [
            ("pick", &picked),
            ("one", &delegated),
            ("one", &delegated),
            ("two", &delegated),
            ("three", &delegated),
        ] {
            let key = ProviderSessionAffinityKey::try_new(session).unwrap();
            let selected = selector
                .select(&SelectCodexCredential {
                    protocol: gateway_protocol::openai::OPENAI_PROTOCOL,
                    upstream_model: "gpt-5.4",
                    request_url: &url,
                    attempt,
                    session_affinity_key: Some(&key),
                })
                .await
                .unwrap();
            actual.push(selected.account_id().as_str().to_owned());
        }
        assert_eq!(
            actual,
            [
                "acct_second",
                "acct_fallback",
                "acct_fallback",
                "acct_first",
                third
            ]
        );
    }
}
