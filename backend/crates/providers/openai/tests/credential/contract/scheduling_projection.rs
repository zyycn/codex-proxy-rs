//! 验证会话候选投影的容量口径、实时准入、隔离与有界失效

use std::sync::atomic::{AtomicBool, Ordering};

use futures::FutureExt;
use gateway_core::account::{AccountAffinity, AccountRuntimeSignals};
use gateway_core::error::{StoreError, StoreErrorKind};
use gateway_core::provider_ports::ProviderCooldown;
use provider_openai::credential::{ApiKeyProtocol, ResponsesTransport};
use tokio::sync::Notify;

use super::*;

fn projection_attempt(
    client_key: &str,
    scope: Arc<FrozenAccountScope>,
    policy: AccountSelectionPolicy,
) -> AttemptContext {
    AttemptContext::new(
        RequestAttemptContext::new(
            ModelRequestId::new("req_projection").unwrap(),
            ClientApiKeyId::new(client_key).unwrap(),
        )
        .with_trace(gateway_core::diagnostics::TraceContext::new(
            "req_projection",
        )),
        NonZeroU32::new(1).unwrap(),
        SystemTime::now() + Duration::from_secs(30),
        policy,
        AccountAttemptContext::new(BTreeSet::new(), None, None).with_account_scope(scope),
        None,
        CancellationToken::new(),
    )
}

async fn select(
    selector: &CodexCredentialSelector,
    attempt: &AttemptContext,
    key: &ProviderSessionAffinityKey,
    model: &str,
) -> Result<provider_openai::credential::CodexCredentialLease, CredentialSelectionError> {
    selector
        .select(&SelectCodexCredential {
            protocol: gateway_protocol::openai::OPENAI_PROTOCOL,
            upstream_model: model,
            request_url: &Url::parse(OFFICIAL_CODEX_BASE_URL).unwrap(),
            attempt,
            session_affinity_key: Some(key),
        })
        .await
}

fn signal(in_flight: u32) -> AccountRuntimeSignals {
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

#[tokio::test]
async fn healthy_binding_reuses_complete_capacity_and_refreshes_selected_account() {
    for strategy in [
        RotationStrategy::Smart,
        RotationStrategy::QuotaResetPriority,
    ] {
        let store = Arc::new(MemoryAccountStore::default());
        create_account(&store, "acct_first", "test-first");
        create_account(&store, "acct_second", "test-second");
        let leases = Arc::new(TestLeaseCoordinator::default());
        let first = ProviderAccountId::new("acct_first").unwrap();
        leases
            .signals
            .lock()
            .unwrap()
            .insert(ProviderAccountId::new("acct_second").unwrap(), signal(1));
        let selector = selector(&store, leases.clone());
        let attempt = attempt_with_rotation(strategy);
        let key = ProviderSessionAffinityKey::try_new("projection-capacity").unwrap();
        drop(select(&selector, &attempt, &key, "gpt-5.4").await.unwrap());

        store.fail_provider_listing();
        leases
            .signals
            .lock()
            .unwrap()
            .insert(first.clone(), signal(1));
        let selected = select(&selector, &attempt, &key, "gpt-5.4").await.unwrap();
        let capacity = selected.capacity_snapshot().unwrap();
        assert_eq!(selected.account_id(), &first);
        assert_eq!((capacity.used_slots(), capacity.total_slots()), (3, 4));
        assert_eq!(store.provider_list_reads(), 1);
        assert_eq!(store.account_reads(), 1);
        assert_eq!(
            store.planned_reset_reads.load(Ordering::SeqCst),
            usize::from(strategy == RotationStrategy::QuotaResetPriority)
        );
    }
}

#[tokio::test]
async fn changed_owner_and_lease_contention_refresh_the_complete_pool() {
    for reason in ["disabled", "cooldown", "lease_busy"] {
        let store = Arc::new(MemoryAccountStore::default());
        create_account(&store, "acct_first", "test-first");
        create_account(&store, "acct_second", "test-second");
        let leases = Arc::new(TestLeaseCoordinator::default());
        let cooldowns = Arc::new(MemoryCooldownPort::new());
        let selector = selector_with_runtime(
            &store,
            leases.clone(),
            Arc::new(MemorySessionAffinity::default()),
            Arc::new(AccountFeedbackStats::default()),
            cooldowns.clone(),
        );
        let attempt = projection_attempt(
            "key_codex_contract",
            contract_account_scope(),
            account_policy().with_account_affinity(AccountAffinity::Preferred),
        );
        let key = ProviderSessionAffinityKey::try_new("projection-refresh").unwrap();
        let selected = select(&selector, &attempt, &key, "gpt-5.4").await.unwrap();
        let first = selected.account_id().clone();
        drop(selected);
        match reason {
            "disabled" => store.set_enabled(&first, false).await.unwrap(),
            "cooldown" => {
                cooldowns
                    .put_if_later(ProviderCooldown::new(
                        first.clone(),
                        store.account(first.as_str()).unwrap().revision(),
                        SystemTime::now() + Duration::from_secs(60),
                    ))
                    .await
                    .unwrap();
            }
            "lease_busy" => {
                leases.busy_accounts.lock().unwrap().insert(first.clone());
            }
            _ => unreachable!(),
        }
        let selected = select(&selector, &attempt, &key, "gpt-5.4").await.unwrap();
        assert_ne!(selected.account_id(), &first, "{reason}");
        assert_eq!(store.provider_list_reads(), 2, "{reason}");
    }
}

#[tokio::test]
async fn projection_is_isolated_by_client_scope_model_protocol_and_account_policy() {
    for changed in ["client", "scope", "model", "protocol", "concurrency"] {
        let store = Arc::new(MemoryAccountStore::default());
        create_account(&store, "acct_first", "test-first");
        create_account(&store, "acct_second", "test-second");
        let selector = selector(&store, Arc::new(TestLeaseCoordinator::default()));
        let key = ProviderSessionAffinityKey::try_new("projection-isolation").unwrap();
        let initial = attempt(BTreeSet::new());
        drop(select(&selector, &initial, &key, "gpt-5.4").await.unwrap());
        store.fail_provider_listing();
        let scope = if changed == "scope" {
            Arc::new(
                contract_account_scope()
                    .excluding_account(ProviderAccountId::new("acct_second").unwrap()),
            )
        } else {
            contract_account_scope()
        };
        let policy = if changed == "concurrency" {
            AccountSelectionPolicy::new(RotationStrategy::Smart, NonZeroU32::new(3).unwrap())
        } else {
            account_policy()
        };
        let attempt = projection_attempt(
            if changed == "client" {
                "key_another"
            } else {
                "key_codex_contract"
            },
            scope,
            policy,
        );
        let error = selector
            .select(&SelectCodexCredential {
                protocol: if changed == "protocol" {
                    gateway_protocol::chat_completions::CHAT_PROTOCOL
                } else {
                    gateway_protocol::openai::OPENAI_PROTOCOL
                },
                upstream_model: if changed == "model" {
                    "gpt-5.5"
                } else {
                    "gpt-5.4"
                },
                request_url: &Url::parse(OFFICIAL_CODEX_BASE_URL).unwrap(),
                attempt: &attempt,
                session_affinity_key: Some(&key),
            })
            .await
            .unwrap_err();
        assert!(
            matches!(error, CredentialSelectionError::Store(_)),
            "{changed}: {error:?}"
        );
    }
}

#[tokio::test]
async fn expired_projection_requires_a_complete_read() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_first", "test-first");
    let selector = selector(&store, Arc::new(TestLeaseCoordinator::default()));
    let attempt = attempt(BTreeSet::new());
    let key = ProviderSessionAffinityKey::try_new("projection-expiry").unwrap();
    drop(select(&selector, &attempt, &key, "gpt-5.4").await.unwrap());
    store.fail_provider_listing();
    tokio::time::sleep(Duration::from_millis(220)).await;
    assert!(matches!(
        select(&selector, &attempt, &key, "gpt-5.4").await,
        Err(CredentialSelectionError::Store(_)),
    ));
}

#[tokio::test]
async fn projection_entry_budget_evicts_older_models() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_first", "test-first");
    let selector = selector(&store, Arc::new(TestLeaseCoordinator::default()));
    let attempt = attempt(BTreeSet::new());
    let key = ProviderSessionAffinityKey::try_new("projection-bound").unwrap();
    for index in 0..33 {
        drop(
            select(
                &selector,
                &attempt,
                &key,
                &format!("gpt-projection-{index}"),
            )
            .await
            .unwrap(),
        );
    }
    store.fail_provider_listing();
    drop(
        select(&selector, &attempt, &key, "gpt-projection-32")
            .await
            .unwrap(),
    );
    assert!(matches!(
        select(&selector, &attempt, &key, "gpt-projection-0").await,
        Err(CredentialSelectionError::Store(_)),
    ));
}

#[tokio::test]
async fn projection_fill_merges_equal_keys_and_releases_cancelled_owners() {
    for scenario in ["same_key", "different_key", "cancel_owner"] {
        let store = Arc::new(MemoryAccountStore::default());
        create_account(&store, "acct_first", "test-first");
        create_account(&store, "acct_second", "test-second");
        let affinity = Arc::new(MemorySessionAffinity::default());
        let key = ProviderSessionAffinityKey::try_new("projection-concurrent").unwrap();
        affinity
            .bind(
                &ProviderKind::new("openai").unwrap(),
                &key,
                &ProviderAccountId::new("acct_first").unwrap(),
                Duration::from_secs(60),
            )
            .await
            .unwrap();
        let blocked = Arc::new(AtomicBool::new(true));
        let released = Arc::new(Notify::new());
        let hook_blocked = blocked.clone();
        let hook_released = released.clone();
        let cooldowns = Arc::new(MemoryCooldownPort::new().with_read_hook(Arc::new(move |_| {
            let blocked = hook_blocked.clone();
            let released = hook_released.clone();
            Box::pin(async move {
                if blocked.load(Ordering::SeqCst) {
                    released.notified().await;
                }
                Ok(())
            })
        })));
        let selector = selector_with_runtime(
            &store,
            Arc::new(TestLeaseCoordinator::default()),
            affinity,
            Arc::new(AccountFeedbackStats::default()),
            cooldowns,
        );
        let attempt = attempt(BTreeSet::new());
        let mut first = Box::pin(select(&selector, &attempt, &key, "gpt-5.4"));
        assert!(first.as_mut().now_or_never().is_none());
        let mut second = Box::pin(select(
            &selector,
            &attempt,
            &key,
            if scenario == "different_key" {
                "gpt-5.5"
            } else {
                "gpt-5.4"
            },
        ));
        assert!(second.as_mut().now_or_never().is_none());
        assert_eq!(
            store.provider_list_reads(),
            if scenario == "different_key" { 2 } else { 1 }
        );
        blocked.store(false, Ordering::SeqCst);
        released.notify_waiters();
        if scenario == "cancel_owner" {
            drop(first);
            drop(second.await.unwrap());
            assert_eq!(store.provider_list_reads(), 2);
        } else {
            let (first, second) = futures::join!(first, second);
            drop(first.unwrap());
            drop(second.unwrap());
        }
    }
}

#[tokio::test]
async fn transport_checks_retry_conflicts_and_isolate_invalid_and_other_protocol_accounts() {
    check_transport_conflict(false, StoreErrorKind::Conflict, "acct_other").await;
}

#[tokio::test]
async fn later_revision_conflict_does_not_mask_an_earlier_snapshot_change() {
    check_transport_conflict(true, StoreErrorKind::Conflict, "acct_first").await;
}

#[tokio::test]
async fn later_store_failure_does_not_mask_an_earlier_snapshot_change() {
    check_transport_conflict(true, StoreErrorKind::Unavailable, "acct_first").await;
}

async fn transport_store(first_protocol: ApiKeyProtocol) -> Arc<MemoryAccountStore> {
    let store = Arc::new(MemoryAccountStore::default());
    for (id, protocol) in [
        ("acct_first", first_protocol),
        ("acct_other", ApiKeyProtocol::Responses),
        ("acct_second", ApiKeyProtocol::Responses),
    ] {
        store
            .seed_api_key_for_protocol(
                id,
                "https://example.com/v1".to_owned(),
                ResponsesTransport::Http,
                protocol,
            )
            .await;
    }
    store
}

async fn corrupt_api_key(store: &MemoryAccountStore, id: &str) {
    use gateway_core::account::{NewProviderAccount, PlaintextCredential};

    let account = store.account(id).unwrap();
    store.delete_account(account.id()).await.unwrap();
    store
        .create_account(NewProviderAccount {
            account,
            credential: PlaintextCredential::new(serde_json::Map::new()),
            model_access: None,
        })
        .await
        .unwrap();
}

async fn check_transport_conflict(
    disable_first: bool,
    later_error: StoreErrorKind,
    expected_conflict: &str,
) {
    let store = transport_store(ApiKeyProtocol::Messages).await;
    corrupt_api_key(&store, "acct_other").await;
    store.on_credential_load(Arc::new(move |store, id, count| {
        Box::pin(async move {
            if count == 1 && disable_first {
                // 停用不改变凭据版本，只有首轮批读会遇到第二项的错误
                store.set_enabled(id, false).await?;
            } else if count == 2 && store.provider_list_reads() == 1 {
                return Err(StoreError::new(later_error));
            }
            Ok(())
        })
    }));
    let leases = Arc::new(TestLeaseCoordinator::default());
    let selector = selector(&store, leases.clone());
    let key = ProviderSessionAffinityKey::try_new("transport-checks").unwrap();
    let attempt = projection_attempt(
        "key_codex_contract",
        contract_account_scope(),
        account_policy(),
    );
    let lease = select(&selector, &attempt, &key, "gpt-5.4").await.unwrap();
    assert_eq!(lease.account_id().as_str(), "acct_second");
    assert_eq!(store.provider_list_reads(), 2);
    // 初次读到第二项失败，重选复核剩余两项，最后单独重读入选账号
    assert_eq!(store.credential_loads(), 5);
    assert_eq!(leases.requests.lock().unwrap().len(), 1);
    assert_eq!(lease.capacity_snapshot().unwrap().total_slots(), 2);
    let trace = attempt.trace().snapshot().unwrap();
    let conflict = trace["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|event| event["stage"] == "account.snapshot_conflict")
        .unwrap();
    assert_eq!(conflict["data"]["accountId"], expected_conflict);
    assert_eq!(conflict["data"]["credentialRevision"], 1);
}

#[tokio::test]
async fn transport_checks_preserve_the_first_store_failure_without_rereading_the_prefix() {
    use gateway_core::error::StoreErrorKind::{InvalidData, InvalidState, Unavailable};

    for original in [InvalidData, InvalidState, Unavailable] {
        let store = transport_store(ApiKeyProtocol::Responses).await;
        store.on_credential_load(Arc::new(move |store, id, count| {
            Box::pin(async move {
                if count == 2 {
                    assert_eq!(id.as_str(), "acct_other");
                    // 首项在读回后才停用，补读会把本次错误误报成先前的快照冲突
                    let first = ProviderAccountId::new("acct_first").unwrap();
                    store.set_enabled(&first, false).await?;
                    return Err(StoreError::new(original));
                }
                Ok(())
            })
        }));
        let leases = Arc::new(TestLeaseCoordinator::default());
        let selector = selector(&store, leases.clone());
        let key = ProviderSessionAffinityKey::try_new("transport-store-failure").unwrap();
        let attempt = attempt(BTreeSet::new());
        let error = select(&selector, &attempt, &key, "gpt-5.4")
            .await
            .unwrap_err();
        let CredentialSelectionError::Store(source) = error else {
            panic!("expected the original store failure");
        };
        let failure = source
            .source()
            .unwrap()
            .downcast_ref::<StoreError>()
            .unwrap();
        assert_eq!(failure.kind(), original);
        assert_eq!(store.credential_loads(), 2);
        assert_eq!(store.provider_list_reads(), 1);
        assert!(leases.requests.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn pinned_transport_check_reports_invalid_data_without_rotating() {
    let store = transport_store(ApiKeyProtocol::Responses).await;
    let id = ProviderAccountId::new("acct_first").unwrap();
    corrupt_api_key(&store, id.as_str()).await;
    let attempt = attempt_with_required(BTreeSet::new(), Some(id));
    let leases = Arc::new(TestLeaseCoordinator::default());
    let selector = selector(&store, leases.clone());
    let key = ProviderSessionAffinityKey::try_new("transport-pinned").unwrap();
    assert!(matches!(
        select(&selector, &attempt, &key, "gpt-5.4").await,
        Err(CredentialSelectionError::InvalidCredential(_))
    ));
    assert_eq!(store.credential_loads(), 1);
    assert_eq!(store.provider_list_reads(), 0);
    assert!(leases.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn missing_later_row_does_not_mask_an_earlier_snapshot_change() {
    let store = transport_store(ApiKeyProtocol::Responses).await;
    store.on_credential_load(Arc::new(|store, id, count| {
        Box::pin(async move {
            if count == 1 {
                store.set_enabled(id, false).await?;
            } else if count == 2 {
                store.delete_account(id).await?;
            }
            Ok(())
        })
    }));
    let leases = Arc::new(TestLeaseCoordinator::default());
    let selector = selector(&store, leases.clone());
    let key = ProviderSessionAffinityKey::try_new("transport-deleted").unwrap();
    let attempt = attempt(BTreeSet::new());
    let lease = select(&selector, &attempt, &key, "gpt-5.4").await.unwrap();
    assert!(lease.account().enabled());
    assert_eq!(lease.account_id().as_str(), "acct_second");
    assert_eq!(store.provider_list_reads(), 2);
    assert_eq!(store.credential_loads(), 4);
    assert_eq!(leases.requests.lock().unwrap().len(), 1);
    assert_eq!(lease.capacity_snapshot().unwrap().total_slots(), 2);
}

#[tokio::test]
async fn single_bound_account_retries_lease_contention_without_a_queue() {
    let store = Arc::new(MemoryAccountStore::default());
    let id = ProviderAccountId::new("acct_first").unwrap();
    create_account(&store, id.as_str(), "test-first");
    let leases = Arc::new(TestLeaseCoordinator::default());
    let selector = selector(&store, leases.clone());
    let scope =
        contract_account_scope().restricted_to(&BTreeSet::new(), &BTreeSet::from([id.clone()]));
    let attempt = projection_attempt(
        "key_codex_contract",
        Arc::new(scope),
        account_policy().with_queue(gateway_core::concurrency::ConcurrencyQueuePolicy {
            max_waiting: 0,
            timeout: Duration::ZERO,
        }),
    );
    let key = ProviderSessionAffinityKey::try_new("single-account-contention").unwrap();
    drop(select(&selector, &attempt, &key, "gpt-5.4").await.unwrap());
    // 模拟热绑定首次准入与其他请求竞争，重新读取凭据时名额已经释放
    *leases.busy.lock().unwrap() = true;
    let admissions = leases.clone();
    store.on_credential_load(Arc::new(move |_, _, _| {
        if admissions.requests.lock().unwrap().len() == 2 {
            *admissions.busy.lock().unwrap() = false;
        }
        Box::pin(async { Ok(()) })
    }));
    let lease = select(&selector, &attempt, &key, "gpt-5.4").await.unwrap();
    assert_eq!(lease.account_id(), &id);
    assert_eq!(leases.requests.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn single_account_wait_does_not_expand_the_same_pool_twice() {
    let store = Arc::new(MemoryAccountStore::default());
    let id = ProviderAccountId::new("acct_first").unwrap();
    create_account(&store, id.as_str(), "test-first");
    let leases = Arc::new(TestLeaseCoordinator::default());
    let selector = selector(&store, leases.clone());
    let scope =
        contract_account_scope().restricted_to(&BTreeSet::new(), &BTreeSet::from([id.clone()]));
    let attempt = projection_attempt(
        "key_codex_contract",
        Arc::new(scope),
        account_policy().with_queue(gateway_core::concurrency::ConcurrencyQueuePolicy {
            max_waiting: 2,
            timeout: Duration::from_secs(3),
        }),
    );
    let key = ProviderSessionAffinityKey::try_new("single-account-queue").unwrap();
    drop(select(&selector, &attempt, &key, "gpt-5.4").await.unwrap());
    leases.signals.lock().unwrap().insert(id.clone(), signal(2));
    let mut waiting = Box::pin(select(&selector, &attempt, &key, "gpt-5.4"));
    assert!(waiting.as_mut().now_or_never().is_none());
    assert_eq!(store.provider_list_reads() + store.account_reads(), 2);
    leases.signals.lock().unwrap().clear();
    let lease = waiting.await.unwrap();
    assert_eq!(lease.account_id(), &id);
    assert_eq!(lease.capacity_snapshot().unwrap().total_slots(), 2);
    assert_eq!(store.provider_list_reads() + store.account_reads(), 3);
}

#[tokio::test]
async fn strict_bound_waiters_recheck_only_their_account_until_capacity_opens() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_first", "test-first");
    create_account(&store, "acct_second", "test-second");
    let leases = Arc::new(TestLeaseCoordinator::default());
    let selector = selector_with_runtime(
        &store,
        leases.clone(),
        Arc::new(MemorySessionAffinity::default()),
        Arc::new(AccountFeedbackStats::default()),
        Arc::new(MemoryCooldownPort::new()),
    );
    let key = ProviderSessionAffinityKey::try_new("queued-projection").unwrap();
    let queue_policy =
        account_policy().with_queue(gateway_core::concurrency::ConcurrencyQueuePolicy {
            max_waiting: 10,
            timeout: Duration::from_secs(3),
        });
    let first_attempt =
        projection_attempt("key_codex_contract", contract_account_scope(), queue_policy);
    let second_attempt =
        projection_attempt("key_codex_contract", contract_account_scope(), queue_policy);
    drop(
        select(&selector, &first_attempt, &key, "gpt-5.4")
            .await
            .unwrap(),
    );
    for id in ["acct_first", "acct_second"] {
        leases
            .signals
            .lock()
            .unwrap()
            .insert(ProviderAccountId::new(id).unwrap(), signal(100));
    }
    let mut first = Box::pin(select(&selector, &first_attempt, &key, "gpt-5.4"));
    assert!(first.as_mut().now_or_never().is_none());
    let mut second = Box::pin(select(&selector, &second_attempt, &key, "gpt-5.4"));
    assert!(second.as_mut().now_or_never().is_none());
    let initial_reads = store.provider_list_reads();
    assert_eq!(initial_reads, 1);
    let release = async {
        tokio::time::sleep(Duration::from_millis(650)).await;
        assert_eq!(store.provider_list_reads(), initial_reads);
        leases.signals.lock().unwrap().clear();
    };
    let (first, second, ()) = tokio::time::timeout(Duration::from_secs(3), async {
        futures::join!(first, second, release)
    })
    .await
    .unwrap();
    for lease in [first.unwrap(), second.unwrap()] {
        assert_eq!(lease.capacity_snapshot().unwrap().total_slots(), 4);
    }
}

#[tokio::test]
async fn strict_queue_failure_reselects_once_and_only_rebinds_after_admission() {
    use gateway_core::concurrency::{ConcurrencyQueuePolicy, QueueRejection};
    for (full, spare, enabled) in [
        (false, true, true),
        (true, true, true),
        (false, false, true),
        (true, false, true),
        (false, true, false),
    ] {
        let store = Arc::new(MemoryAccountStore::default());
        create_account(&store, "acct_first", "test-first");
        create_account(&store, "acct_second", "test-second");
        let first = ProviderAccountId::new("acct_first").unwrap();
        let second = ProviderAccountId::new("acct_second").unwrap();
        let leases = Arc::new(TestLeaseCoordinator::default());
        let selector = selector_with_runtime(
            &store,
            leases.clone(),
            Arc::new(MemorySessionAffinity::default()),
            Arc::new(AccountFeedbackStats::default()),
            Arc::new(MemoryCooldownPort::new()),
        );
        let policy = account_policy()
            .with_queue(ConcurrencyQueuePolicy {
                max_waiting: 1,
                timeout: Duration::from_millis(150),
            })
            .with_switch_account_on_queue_failure(enabled);
        let context = || projection_attempt("key_codex_contract", contract_account_scope(), policy);
        let key = ProviderSessionAffinityKey::try_new("strict-queue-failure").unwrap();
        assert_eq!(
            select(&selector, &context(), &key, "gpt-5.4")
                .await
                .unwrap()
                .account_id(),
            &first
        );
        leases
            .signals
            .lock()
            .unwrap()
            .insert(first.clone(), signal(2));
        if !spare {
            leases
                .signals
                .lock()
                .unwrap()
                .insert(second.clone(), signal(2));
        }
        let head_ctx = context();
        let mut head = Box::pin(select(&selector, &head_ctx, &key, "gpt-5.4"));
        if full {
            assert!(head.as_mut().now_or_never().is_none());
        }
        let ctx = context();
        let mut pending = Box::pin(select(&selector, &ctx, &key, "gpt-5.4"));
        if !full {
            // B 即使空闲也不能在 A 的等待期内直接分流
            assert!(pending.as_mut().now_or_never().is_none());
        }
        let result = pending.await;
        let reason = if full {
            QueueRejection::Full
        } else {
            QueueRejection::Timeout
        };
        let snapshot = ctx.trace().snapshot().unwrap();
        let migrations = snapshot["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|event| event["stage"] == "account.binding.migrated")
            .map(|event| &event["data"])
            .collect::<Vec<_>>();
        if spare && enabled {
            assert_eq!(
                migrations,
                vec![&json!({
                    "reason": reason.to_string(),
                    "fromAccountId": first.as_str(),
                    "toAccountId": second.as_str(),
                })]
            );
        } else {
            assert!(migrations.is_empty());
        }
        let expected = if spare && enabled {
            assert_eq!(result.unwrap().account_id(), &second);
            &second
        } else {
            assert!(
                matches!(result, Err(CredentialSelectionError::QueueRejected(actual)) if actual == reason)
            );
            &first
        };
        drop(head);
        leases.signals.lock().unwrap().clear();
        assert_eq!(
            select(&selector, &context(), &key, "gpt-5.4")
                .await
                .unwrap()
                .account_id(),
            expected
        );
    }
}

#[tokio::test]
async fn account_queue_timeout_can_reselect_for_preferred_and_sessionless_requests() {
    for (mode, has_session) in [
        (AccountAffinity::Preferred, true),
        (AccountAffinity::Strict, false),
    ] {
        let store = Arc::new(MemoryAccountStore::default());
        create_account(&store, "acct_first", "test-first");
        create_account(&store, "acct_second", "test-second");
        let first = ProviderAccountId::new("acct_first").unwrap();
        let second = ProviderAccountId::new("acct_second").unwrap();
        let leases = Arc::new(TestLeaseCoordinator::default());
        let selector = selector(&store, leases.clone());
        let policy = account_policy()
            .with_account_affinity(mode)
            .with_switch_account_on_queue_failure(true)
            .with_queue(gateway_core::concurrency::ConcurrencyQueuePolicy {
                max_waiting: 1,
                timeout: Duration::from_millis(30),
            });
        let ctx = projection_attempt("key_codex_contract", contract_account_scope(), policy);
        let key = ProviderSessionAffinityKey::try_new("queue-fallback").unwrap();
        let request = SelectCodexCredential {
            protocol: gateway_protocol::openai::OPENAI_PROTOCOL,
            upstream_model: "gpt-5.4",
            request_url: &Url::parse(OFFICIAL_CODEX_BASE_URL).unwrap(),
            attempt: &ctx,
            session_affinity_key: has_session.then_some(&key),
        };
        assert_eq!(
            selector.select(&request).await.unwrap().account_id(),
            &first
        );
        for id in [&first, &second] {
            leases.signals.lock().unwrap().insert(id.clone(), signal(2));
        }
        let mut pending = Box::pin(selector.select(&request));
        assert!(pending.as_mut().now_or_never().is_none());
        // B 在排队后恢复，等待时限短于队首重查周期，只有最后一次立即选号能取到 B
        leases.signals.lock().unwrap().remove(&second);
        assert_eq!(pending.await.unwrap().account_id(), &second);
        if mode == AccountAffinity::Preferred {
            leases.signals.lock().unwrap().remove(&first);
            assert_eq!(
                selector.select(&request).await.unwrap().account_id(),
                &first
            );
        }
    }
}

#[tokio::test]
async fn movable_waiters_use_other_accounts_even_before_queue_promotion() {
    for (mode, has_session, bind_session) in [
        (AccountAffinity::Strict, false, false),
        (AccountAffinity::Strict, true, false),
        (AccountAffinity::Preferred, true, true),
    ] {
        for has_waiter_ahead in [false, true] {
            let store = Arc::new(MemoryAccountStore::default());
            create_account(&store, "acct_first", "test-first");
            create_account(&store, "acct_second", "test-second");
            let first = ProviderAccountId::new("acct_first").unwrap();
            let second = ProviderAccountId::new("acct_second").unwrap();
            let leases = Arc::new(TestLeaseCoordinator::default());
            let feedback = Arc::new(AccountFeedbackStats::default());
            for _ in 0..4 {
                feedback.report(
                    &ProviderKind::new("openai").unwrap(),
                    &second,
                    AccountAttemptFeedback::Failed {
                        first_output_ms: None,
                    },
                );
            }
            let selector = selector_with_runtime(
                &store,
                leases.clone(),
                Arc::new(MemorySessionAffinity::default()),
                feedback,
                Arc::new(MemoryCooldownPort::new()),
            );
            // 健康分保证请求排入 A，已有队首时也不因 B 的队列较短而提前排入 B
            let policy = account_policy()
                .with_queue(gateway_core::concurrency::ConcurrencyQueuePolicy {
                    max_waiting: 10,
                    timeout: Duration::from_secs(5),
                })
                .with_smart_scheduling(
                    gateway_core::account::SmartSchedulingConfig::new([
                        0.0, 0.0, 1.0, 0.0, 0.0, 0.2,
                    ])
                    .unwrap(),
                );
            let head_attempt =
                projection_attempt("key_codex_contract", contract_account_scope(), policy);
            let head_key = ProviderSessionAffinityKey::try_new("fixed-head").unwrap();
            assert_eq!(
                select(&selector, &head_attempt, &head_key, "gpt-5.4")
                    .await
                    .unwrap()
                    .account_id(),
                &first,
            );
            let attempt = projection_attempt(
                "key_codex_contract",
                contract_account_scope(),
                policy.with_account_affinity(mode),
            );
            let key = ProviderSessionAffinityKey::try_new("movable-waiter").unwrap();
            if bind_session {
                assert_eq!(
                    select(&selector, &attempt, &key, "gpt-5.4")
                        .await
                        .unwrap()
                        .account_id(),
                    &first,
                );
            }
            for id in [&first, &second] {
                leases.signals.lock().unwrap().insert(id.clone(), signal(2));
            }
            let mut head = Box::pin(select(&selector, &head_attempt, &head_key, "gpt-5.4"));
            if has_waiter_ahead {
                assert!(head.as_mut().now_or_never().is_none());
            }
            let request = SelectCodexCredential {
                protocol: gateway_protocol::openai::OPENAI_PROTOCOL,
                upstream_model: "gpt-5.4",
                request_url: &Url::parse(OFFICIAL_CODEX_BASE_URL).unwrap(),
                attempt: &attempt,
                session_affinity_key: has_session.then_some(&key),
            };
            let mut pending = Box::pin(selector.select(&request));
            assert!(pending.as_mut().now_or_never().is_none());
            // A 及其队首始终占位，只释放 B，验证请求能在晋升或超时前使用新空位
            leases.signals.lock().unwrap().remove(&second);
            let selected = tokio::time::timeout(Duration::from_secs(2), pending)
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "missed free account: mode={mode:?}, has_waiter_ahead={has_waiter_ahead}"
                    )
                })
                .unwrap();
            assert_eq!(selected.account_id(), &second);
            let capacity = selected.capacity_snapshot().unwrap();
            assert_eq!((capacity.used_slots(), capacity.total_slots()), (3, 4));
            if has_waiter_ahead {
                assert!(head.as_mut().now_or_never().is_none());
            }
        }
    }
}
