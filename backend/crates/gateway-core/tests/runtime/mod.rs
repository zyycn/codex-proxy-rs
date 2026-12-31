//! 验证运行时快照发布、版本对账与并发更新行为

use std::collections::BTreeMap;
mod protection;
mod publications;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use futures::channel::{mpsc, oneshot};
use futures::executor::block_on;
use futures::future::BoxFuture;

use gateway_core::account::ProviderAccountId;
use gateway_core::lifecycle::CancellationToken;
use gateway_core::policy::{ClientApiKeyId, PlaintextClientApiKey, RateLimits};
use gateway_core::routing::snapshot::{
    RuntimeSnapshotCompiler, SnapshotAccountGroupFacts, SnapshotAccountGroupMemberFacts,
    SnapshotClientPolicyFacts, SnapshotFacts, SnapshotProviderAccountFacts, SnapshotStoreError,
    SnapshotStorePort,
};
use gateway_core::routing::{
    AccountGroupId, ConfigRevision, ModelCapabilities, ProviderCatalogGeneration,
    ProviderCatalogPort, ProviderCatalogUnavailable, ProviderKind, ProviderModelCapabilities,
    RuntimeSnapshot, UpstreamModelId,
};
use gateway_core::runtime::{
    RuntimeSnapshotHandle, RuntimeSnapshotPublisher, SnapshotControl, SnapshotRevisionStream,
    SnapshotSubscriptionError, SnapshotSubscriptionPort, runtime_revision_needs_refresh,
};
use gateway_core::settings::SettingsValues;
use gateway_core::task::{
    ScheduledTask, WorkerContribution, WorkerCycleContext, WorkerDaemonContext, WorkerKind,
    WorkerRunnable,
};

type ReadGate<T> = Arc<Mutex<Option<oneshot::Receiver<Result<T, SnapshotStoreError>>>>>;

#[derive(Clone)]
struct TestSnapshotStore {
    facts: Arc<Mutex<Result<SnapshotFacts, SnapshotStoreError>>>,
    current_revision: Arc<Mutex<Result<ConfigRevision, SnapshotStoreError>>>,
    next_load: ReadGate<SnapshotFacts>,
    next_revision: ReadGate<ConfigRevision>,
    loads: Arc<AtomicUsize>,
}

impl TestSnapshotStore {
    fn new(facts: Result<SnapshotFacts, SnapshotStoreError>) -> Self {
        let current_revision = facts
            .as_ref()
            .map(SnapshotFacts::config_revision)
            .map_err(Clone::clone);
        Self {
            facts: Arc::new(Mutex::new(facts)),
            current_revision: Arc::new(Mutex::new(current_revision)),
            next_load: Arc::default(),
            next_revision: Arc::default(),
            loads: Arc::default(),
        }
    }
}

impl SnapshotStorePort for TestSnapshotStore {
    fn load_snapshot_facts(&self) -> BoxFuture<'_, Result<SnapshotFacts, SnapshotStoreError>> {
        Box::pin(async move {
            self.loads.fetch_add(1, Ordering::SeqCst);
            let gate = self.next_load.lock().expect("load gate lock").take();
            if let Some(gate) = gate {
                return gate.await.expect("release load");
            }
            self.facts.lock().expect("facts lock").clone()
        })
    }

    fn current_config_revision(&self) -> BoxFuture<'_, Result<ConfigRevision, SnapshotStoreError>> {
        Box::pin(async move {
            let gate = self
                .next_revision
                .lock()
                .expect("revision gate lock")
                .take();
            if let Some(gate) = gate {
                return gate.await.expect("release revision read");
            }
            self.current_revision.lock().expect("revision lock").clone()
        })
    }
}

#[derive(Default)]
struct TestSnapshotSubscriptions {
    published: Mutex<Vec<ConfigRevision>>,
    stream: Mutex<Option<SnapshotRevisionStream>>,
    next_publish: Mutex<Option<oneshot::Receiver<Result<(), SnapshotSubscriptionError>>>>,
}

impl SnapshotSubscriptionPort for TestSnapshotSubscriptions {
    fn publish_snapshot_revision(
        &self,
        revision: ConfigRevision,
    ) -> BoxFuture<'_, Result<(), SnapshotSubscriptionError>> {
        Box::pin(async move {
            let gate = self.next_publish.lock().expect("publish gate lock").take();
            if let Some(gate) = gate {
                gate.await.expect("release notification")?;
            }
            self.published
                .lock()
                .expect("published lock")
                .push(revision);
            Ok(())
        })
    }

    fn subscribe_snapshot_revisions(
        &self,
    ) -> BoxFuture<'_, Result<SnapshotRevisionStream, SnapshotSubscriptionError>> {
        Box::pin(async move {
            Ok(self
                .stream
                .lock()
                .expect("subscription stream lock")
                .take()
                .unwrap_or_else(|| Box::pin(futures::stream::pending())))
        })
    }
}

#[test]
fn runtime_revision_reconciliation_should_refresh_missing_or_stale_snapshot() {
    assert!(!runtime_revision_needs_refresh(Some(7), 7));
    assert!(runtime_revision_needs_refresh(Some(6), 7));
    assert!(runtime_revision_needs_refresh(Some(8), 7));
    assert!(runtime_revision_needs_refresh(None, 7));
}

#[test]
fn handle_should_keep_request_snapshot_frozen_across_publish() {
    let handle = RuntimeSnapshotHandle::new(empty_snapshot(1));
    let frozen = handle.acquire().expect("initial snapshot");

    handle.publish(empty_snapshot(2));

    assert_eq!(frozen.revision().get(), 1);
    assert_eq!(handle.revision().map(ConfigRevision::get), Some(2));
}

#[test]
fn publisher_should_refresh_locally_and_notify_committed_revision() {
    let store = Arc::new(TestSnapshotStore::new(Ok(facts(2, 2))));
    let compiler = Arc::new(compiler(store));
    let handle = RuntimeSnapshotHandle::new(empty_snapshot(1));
    let subscriptions = Arc::new(TestSnapshotSubscriptions::default());
    let publisher = RuntimeSnapshotPublisher::new(compiler, handle.clone(), subscriptions.clone());

    block_on(publisher.publish_committed(revision(2)));

    assert_eq!(handle.revision().map(ConfigRevision::get), Some(2));
    assert_eq!(
        subscriptions
            .published
            .lock()
            .expect("published lock")
            .as_slice(),
        &[revision(2)],
    );
}

#[test]
fn publication_reuses_unchanged_prompt_rules_and_applies_new_protection_versions() {
    use gateway_core::operation::{GenerateRequest, Operation, ProtocolPayload};

    let configured = |version, replacement: &str| {
        let rules = serde_json::from_value(serde_json::json!([{
            "name": "改写", "matchMode": "regex", "pattern": "a+", "replacement": replacement
        }]))
        .unwrap();
        SnapshotFacts::new(
            revision(version),
            revision(version),
            SettingsValues::new(1, "smart", BTreeMap::new(), None, None)
                .with_prompt_rewrite_rules(rules)
                .with_account_error_protection_revision(version)
                .with_session_error_protection(Default::default(), version),
            vec![],
            vec![],
            vec![SnapshotProviderAccountFacts::new(
                ProviderAccountId::new("acct_audit_keep").unwrap(),
                "audit",
            )],
            vec![],
        )
    };
    let provider = ProviderKind::new("audit").unwrap();
    let rules = |snapshot: &RuntimeSnapshot| {
        snapshot
            .plan_provider_endpoint(
                &provider,
                None,
                &Operation::Generate(GenerateRequest::from_protocol_payload(
                    ProtocolPayload::json_object("audit", Default::default()).unwrap(),
                )),
                snapshot.all_account_scope(),
                &Default::default(),
            )
            .unwrap()
            .prompt_rewrite_rules(&provider)
            .unwrap()
    };
    block_on(async {
        let store = Arc::new(TestSnapshotStore::new(Ok(configured(1, "first"))));
        let handle = RuntimeSnapshotHandle::default();
        let publisher = RuntimeSnapshotPublisher::new(
            Arc::new(compiler(store.clone())),
            handle.clone(),
            Arc::new(TestSnapshotSubscriptions::default()),
        );
        publisher.refresh().await.unwrap();
        let first = handle.acquire().unwrap();
        *store.facts.lock().unwrap() = Ok(configured(2, "first"));
        publisher.publish_committed(revision(2)).await;
        let second = handle.acquire().unwrap();
        assert!(Arc::ptr_eq(&rules(&first), &rules(&second)));
        assert_eq!(second.settings().account_error_protection_revision(), 2);
        let overridden = second.with_settings(first.settings()).unwrap();
        assert_eq!(overridden.settings(), second.settings());

        *store.facts.lock().unwrap() = Ok(configured(3, "next"));
        publisher.refresh().await.unwrap();
        let third = handle.acquire().unwrap();
        assert_eq!(rules(&third).replace_prefix("aaa").as_deref(), Some("next"));
        assert_eq!(
            rules(&first).replace_prefix("aaa").as_deref(),
            Some("first")
        );
    });
}

#[test]
fn committed_account_change_should_publish_without_waiting_for_provider_catalog() {
    block_on(async {
        let store = Arc::new(TestSnapshotStore::new(Ok(scoped_facts(9, true))));
        let catalog = Arc::new(TestCatalog::default());
        catalog.models.lock().expect("models lock").push(
            ProviderModelCapabilities::new(
                UpstreamModelId::new("listed-model").expect("model"),
                ModelCapabilities::new(Default::default(), None),
            )
            .with_catalog_accounts(std::collections::BTreeSet::from([
                ProviderAccountId::new("acct_audit_removed").expect("source account"),
            ])),
        );
        let compiler = Arc::new(catalog_compiler(store.clone(), catalog.clone()));
        let initial = compiler.compile().await.expect("initial snapshot");
        let provider = ProviderKind::new("audit").expect("provider");
        let initial_models = initial.public_models_for_provider(&provider);
        let initial_scope = initial
            .client_policies()
            .next()
            .unwrap()
            .account_scope()
            .clone();
        assert_eq!(
            initial.public_models_for_scope(&initial_scope),
            initial_models
        );
        let handle = RuntimeSnapshotHandle::new(initial.clone());
        let publisher = RuntimeSnapshotPublisher::new(
            compiler,
            handle.clone(),
            Arc::new(TestSnapshotSubscriptions::default()),
        );
        *store.facts.lock().expect("facts lock") = Ok(scoped_facts(10, false));
        *store.current_revision.lock().expect("revision lock") = Ok(revision(10));
        let (release, gate) = oneshot::channel();
        *catalog.next_query.lock().expect("catalog gate lock") = Some(gate);

        publisher.publish_committed(revision(10)).await;
        let committed = handle.acquire().expect("committed snapshot");
        assert_eq!(committed.revision(), revision(10));
        assert!(!removed_account_allowed(&committed));
        assert_eq!(
            committed.public_models_for_provider(&provider),
            initial_models
        );
        assert_eq!(catalog.queries.load(Ordering::SeqCst), 1);
        let committed_scope = committed.client_policies().next().unwrap().account_scope();
        assert!(
            committed
                .public_models_for_scope(committed_scope)
                .is_empty()
        );
        assert_eq!(
            initial.public_models_for_scope(&initial_scope),
            initial_models
        );
        assert_ne!(
            committed.provider_catalog_generations(),
            &catalog.catalog_generations(),
        );

        let mut reconcile = Box::pin(publisher.refresh());
        assert!(futures::poll!(reconcile.as_mut()).is_pending());
        release.send(()).expect("release catalog query");
        reconcile.await.expect("catalog reconciliation");
        assert_eq!(
            handle
                .acquire()
                .expect("reconciled snapshot")
                .provider_catalog_generations(),
            &catalog.catalog_generations(),
        );
    });
}

#[test]
fn committed_account_change_should_preempt_inflight_catalog_reconciliation() {
    block_on(async {
        let store = Arc::new(TestSnapshotStore::new(Ok(scoped_facts(9, true))));
        let catalog = Arc::new(TestCatalog::default());
        let compiler = Arc::new(catalog_compiler(store.clone(), catalog.clone()));
        let initial = compiler.compile().await.expect("initial snapshot");
        let handle = RuntimeSnapshotHandle::new(initial);
        let publisher = RuntimeSnapshotPublisher::new(
            compiler,
            handle.clone(),
            Arc::new(TestSnapshotSubscriptions::default()),
        );

        // 首次提交复用目录，随后对账停在慢 Provider 查询；下一次提交仍须及时撤权
        *store.facts.lock().expect("facts lock") = Ok(scoped_facts(10, true));
        *store.current_revision.lock().expect("revision lock") = Ok(revision(10));
        publisher.publish_committed(revision(10)).await;
        let (release, gate) = oneshot::channel();
        *catalog.next_query.lock().expect("catalog gate lock") = Some(gate);
        let (task, context) = reconciliation_task(&publisher);
        let mut reconcile = task.run_cycle(context.clone());
        assert!(futures::poll!(reconcile.as_mut()).is_pending());
        assert_eq!(catalog.queries.load(Ordering::SeqCst), 2);

        *store.facts.lock().expect("facts lock") = Ok(scoped_facts(11, false));
        *store.current_revision.lock().expect("revision lock") = Ok(revision(11));
        let mut committed = publisher.publish_committed(revision(11));
        assert!(futures::poll!(committed.as_mut()).is_pending());
        assert!(matches!(
            futures::poll!(reconcile.as_mut()),
            std::task::Poll::Ready(Err(_)),
        ));
        assert_eq!(
            futures::poll!(committed.as_mut()),
            std::task::Poll::Ready(()),
        );
        assert!(release.send(()).is_err());
        let current = handle.acquire().expect("committed snapshot");
        assert_eq!(current.revision(), revision(11));
        assert!(!removed_account_allowed(&current));
        assert_ne!(
            current.provider_catalog_generations(),
            &catalog.catalog_generations(),
        );

        task.run_cycle(context).await.expect("next reconciliation");
        assert_eq!(
            handle
                .acquire()
                .expect("reconciled snapshot")
                .provider_catalog_generations(),
            &catalog.catalog_generations(),
        );
    });
}

#[test]
fn publisher_should_suspend_but_still_notify_after_committed_refresh_failure() {
    let store = Arc::new(TestSnapshotStore::new(Err(
        SnapshotStoreError::unavailable(),
    )));
    let handle = RuntimeSnapshotHandle::new(empty_snapshot(1));
    let subscriptions = Arc::new(TestSnapshotSubscriptions::default());
    let publisher = RuntimeSnapshotPublisher::new(
        Arc::new(compiler(store)),
        handle.clone(),
        subscriptions.clone(),
    );

    block_on(publisher.publish_committed(revision(2)));

    assert!(handle.acquire().is_err());
    assert_eq!(
        subscriptions
            .published
            .lock()
            .expect("published lock")
            .as_slice(),
        &[revision(2)],
    );
}

#[test]
fn committed_refresh_reloads_raced_facts_without_losing_revoked_scope() {
    block_on(async {
        let store = Arc::new(TestSnapshotStore::new(Ok(scoped_facts(10, true))));
        let initial = compiler(store.clone())
            .compile()
            .await
            .expect("initial scope");
        let handle = RuntimeSnapshotHandle::new(initial);
        let frozen = handle.acquire().expect("initial request");
        assert!(removed_account_allowed(&frozen));
        let publisher = RuntimeSnapshotPublisher::new(
            Arc::new(compiler(store.clone())),
            handle.clone(),
            Arc::new(TestSnapshotSubscriptions::default()),
        );
        let (release, gate) = oneshot::channel();
        *store.next_load.lock().expect("load gate lock") = Some(gate);
        let mut committed = publisher.publish_committed(revision(11));
        assert!(futures::poll!(committed.as_mut()).is_pending());
        *store.facts.lock().expect("facts lock") = Ok(scoped_facts(11, false));
        *store.current_revision.lock().expect("revision lock") = Ok(revision(11));
        release.send(Ok(facts(10, 11))).expect("release raced read");

        committed.await;

        let current = handle.acquire().expect("latest snapshot remains available");
        assert_eq!(current.revision(), revision(11));
        assert!(!removed_account_allowed(&current));
        assert!(removed_account_allowed(&frozen));
    });
}

#[test]
fn publisher_should_contribute_reconciliation_and_subscription_workers() {
    let store = Arc::new(TestSnapshotStore::new(Ok(facts(1, 1))));
    let publisher = RuntimeSnapshotPublisher::new(
        Arc::new(compiler(store)),
        RuntimeSnapshotHandle::new(empty_snapshot(1)),
        Arc::new(TestSnapshotSubscriptions::default()),
    );

    let contributions = publisher
        .worker_contributions()
        .expect("valid frozen worker definitions");
    let kinds = contributions
        .iter()
        .map(gateway_core::task::WorkerContribution::kind)
        .collect::<Vec<_>>();

    assert_eq!(
        kinds,
        vec![
            WorkerKind::RuntimeSnapshotReconciliation,
            WorkerKind::RuntimeChangeSubscription,
        ],
    );
}

#[test]
fn overlapping_refreshes_should_not_restore_revoked_account_scope() {
    block_on(async {
        let (release, gate) = oneshot::channel();
        let catalog = Arc::new(TestCatalog::default());
        *catalog.next_query.lock().expect("catalog gate lock") = Some(gate);
        let store = Arc::new(TestSnapshotStore::new(Ok(scoped_facts(10, true))));
        let handle = RuntimeSnapshotHandle::new(empty_snapshot(9));
        let publisher = RuntimeSnapshotPublisher::new(
            Arc::new(catalog_compiler(store.clone(), catalog.clone())),
            handle.clone(),
            Arc::new(TestSnapshotSubscriptions::default()),
        );
        let other_publisher = publisher.clone();

        // 旧刷新已读完 revision 10 的完整事实，停在目录查询；不用 sleep 碰调度概率
        let mut old = Box::pin(publisher.refresh());
        assert!(futures::poll!(old.as_mut()).is_pending());
        assert_eq!(catalog.queries.load(Ordering::SeqCst), 1);
        *store.facts.lock().expect("facts lock") = Ok(scoped_facts(11, false));
        *store.current_revision.lock().expect("revision lock") = Ok(revision(11));
        let mut new = Box::pin(other_publisher.refresh());
        assert!(futures::poll!(new.as_mut()).is_pending());
        assert_eq!(store.loads.load(Ordering::SeqCst), 1);
        assert_eq!(handle.revision(), Some(revision(9)));

        release.send(()).expect("release old catalog query");
        assert_eq!(old.await.expect("old refresh"), revision(10));
        let frozen_old = handle.acquire().expect("old request snapshot");
        assert!(removed_account_allowed(&frozen_old));
        assert_eq!(new.await.expect("new refresh"), revision(11));
        let current = handle.acquire().expect("new request snapshot");
        assert!(!removed_account_allowed(&current));
        assert_eq!(current.revision(), revision(11));
        assert!(removed_account_allowed(&frozen_old));
        assert_eq!(frozen_old.revision(), revision(10));
    });
}

#[test]
fn failed_committed_refresh_should_suspend_before_next_publication() {
    block_on(async {
        let (release, gate) = oneshot::channel();
        let store = Arc::new(TestSnapshotStore::new(Ok(facts(11, 11))));
        *store.next_load.lock().expect("load gate lock") = Some(gate);
        let handle = RuntimeSnapshotHandle::new(empty_snapshot(9));
        let subscriptions = Arc::new(TestSnapshotSubscriptions::default());
        let publisher = RuntimeSnapshotPublisher::new(
            Arc::new(compiler(store.clone())),
            handle.clone(),
            subscriptions.clone(),
        );
        let other_publisher = publisher.clone();
        let mut old = publisher.publish_committed(revision(10));
        assert!(futures::poll!(old.as_mut()).is_pending());
        let mut new = other_publisher.publish_committed(revision(11));
        assert!(futures::poll!(new.as_mut()).is_pending());
        assert_eq!(store.loads.load(Ordering::SeqCst), 1);

        release
            .send(Err(SnapshotStoreError::unavailable()))
            .expect("release failed facts read");
        old.await;
        assert!(handle.acquire().is_err());
        new.await;
        assert_eq!(handle.revision(), Some(revision(11)));
        assert_eq!(
            *subscriptions.published.lock().expect("published lock"),
            vec![revision(10), revision(11)],
        );
    });
}

#[test]
fn reconciliation_revision_failure_should_not_suspend_later_committed_refresh() {
    block_on(async {
        let (release, gate) = oneshot::channel();
        let store = Arc::new(TestSnapshotStore::new(Ok(facts(11, 11))));
        *store.next_revision.lock().expect("revision gate lock") = Some(gate);
        let handle = RuntimeSnapshotHandle::new(empty_snapshot(9));
        let publisher = RuntimeSnapshotPublisher::new(
            Arc::new(compiler(store.clone())),
            handle.clone(),
            Arc::new(TestSnapshotSubscriptions::default()),
        );
        let (task, context) = reconciliation_task(&publisher);
        let mut reconcile = task.run_cycle(context);
        assert!(futures::poll!(reconcile.as_mut()).is_pending());
        let mut committed = publisher.publish_committed(revision(11));
        assert!(futures::poll!(committed.as_mut()).is_pending());
        assert!(matches!(
            futures::poll!(reconcile.as_mut()),
            std::task::Poll::Ready(Err(_)),
        ));
        assert_eq!(
            futures::poll!(committed.as_mut()),
            std::task::Poll::Ready(()),
        );
        assert!(
            release
                .send(Err(SnapshotStoreError::unavailable()))
                .is_err()
        );
        assert_eq!(store.loads.load(Ordering::SeqCst), 1);
        assert_eq!(handle.revision(), Some(revision(11)));
        assert!(handle.acquire().is_ok());
    });
}

#[test]
fn subscription_refresh_should_wait_for_inflight_compile_and_reload_authoritative_facts() {
    block_on(async {
        let (release, gate) = oneshot::channel();
        let catalog = Arc::new(TestCatalog::default());
        *catalog.next_query.lock().expect("catalog gate lock") = Some(gate);
        let store = Arc::new(TestSnapshotStore::new(Ok(scoped_facts(10, true))));
        let handle = RuntimeSnapshotHandle::new(empty_snapshot(9));
        let (notifications, stream) = mpsc::unbounded();
        let subscriptions = Arc::new(TestSnapshotSubscriptions {
            stream: Mutex::new(Some(Box::pin(stream))),
            ..TestSnapshotSubscriptions::default()
        });
        let publisher = RuntimeSnapshotPublisher::new(
            Arc::new(catalog_compiler(store.clone(), catalog)),
            handle.clone(),
            subscriptions,
        );
        let task = publisher
            .worker_contributions()
            .expect("workers")
            .into_iter()
            .find_map(|contribution| match contribution {
                WorkerContribution::Registration(registration) => match registration.runnable {
                    WorkerRunnable::Daemon { task, .. } => Some(task),
                    WorkerRunnable::Scheduled { .. } => None,
                },
                WorkerContribution::Disabled { .. } => None,
            })
            .expect("subscription task");
        let cancellation = CancellationToken::new();
        let mut daemon = task.run(WorkerDaemonContext::new(cancellation.clone()));
        let mut old = Box::pin(publisher.refresh());
        assert!(futures::poll!(old.as_mut()).is_pending());
        *store.facts.lock().expect("facts lock") = Ok(scoped_facts(11, false));
        // 通知只是提示，即使版本过期也要在取得发布权后重新读取 Store
        notifications
            .unbounded_send(Ok(revision(3)))
            .expect("notify");
        assert!(futures::poll!(daemon.as_mut()).is_pending());
        assert_eq!(store.loads.load(Ordering::SeqCst), 1);
        assert_eq!(handle.revision(), Some(revision(9)));

        release.send(()).expect("release old catalog query");
        old.await.expect("old refresh");
        assert!(futures::poll!(daemon.as_mut()).is_pending());
        let current = handle.acquire().expect("subscription snapshot");
        assert_eq!(current.revision(), revision(11));
        assert!(!removed_account_allowed(&current));
        cancellation.cancel();
        daemon.await.expect("stop subscription");
    });
}

#[test]
fn admission_reloads_revocations_without_notification_and_requires_the_store() {
    block_on(async {
        let store = Arc::new(TestSnapshotStore::new(Ok(scoped_facts(7, true))));
        let handle = RuntimeSnapshotHandle::default();
        let publisher = RuntimeSnapshotPublisher::new(
            Arc::new(compiler(store.clone())),
            handle.clone(),
            Arc::new(TestSnapshotSubscriptions::default()),
        );
        publisher.refresh().await.unwrap();
        let inflight = handle.acquire().unwrap();
        assert!(removed_account_allowed(&inflight));
        assert_eq!(publisher.confirm_revision().await.unwrap(), revision(7));
        assert_eq!(store.loads.load(Ordering::SeqCst), 1);
        *store.facts.lock().unwrap() = Ok(scoped_facts(8, false));
        *store.current_revision.lock().unwrap() = Ok(revision(8));
        assert_eq!(publisher.confirm_revision().await.unwrap(), revision(8));
        assert!(!removed_account_allowed(&handle.acquire().unwrap()));
        assert!(removed_account_allowed(&inflight));
        *store.current_revision.lock().unwrap() = Err(SnapshotStoreError::unavailable());
        assert!(publisher.confirm_revision().await.is_err());
        *store.current_revision.lock().unwrap() = Ok(revision(6));
        *store.facts.lock().unwrap() = Ok(scoped_facts(6, false));
        assert_eq!(publisher.confirm_revision().await.unwrap(), revision(6));
        assert!(!removed_account_allowed(&handle.acquire().unwrap()));
    });
}

#[test]
fn cluster_readiness_requires_the_current_revision_without_reloading_configuration() {
    use gateway_core::health::{HealthProbe, HealthState};

    block_on(async {
        let store = Arc::new(TestSnapshotStore::new(Ok(facts(7, 7))));
        let publisher = RuntimeSnapshotPublisher::new(
            Arc::new(compiler(store.clone())),
            RuntimeSnapshotHandle::new(empty_snapshot(7)),
            Arc::new(TestSnapshotSubscriptions::default()),
        );
        assert!(publisher.required_for_readiness());
        assert_eq!(publisher.check().await, HealthState::Healthy);
        for current in [
            Ok(revision(8)),
            Ok(revision(6)),
            Err(SnapshotStoreError::unavailable()),
        ] {
            *store.current_revision.lock().unwrap() = current;
            assert!(matches!(publisher.check().await, HealthState::Unhealthy(_)));
        }
        assert_eq!(publisher.published_revision(), Some(revision(7)));
        assert_eq!(store.loads.load(Ordering::SeqCst), 0);
    });
}

#[test]
fn reconciliation_should_fail_closed_on_persisted_revision_rollback_and_recover() {
    block_on(async {
        let store = Arc::new(TestSnapshotStore::new(Ok(facts(7, 7))));
        *store.facts.lock().expect("facts lock") = Err(SnapshotStoreError::unavailable());
        let handle = RuntimeSnapshotHandle::new(empty_snapshot(8));
        let publisher = RuntimeSnapshotPublisher::new(
            Arc::new(compiler(store.clone())),
            handle.clone(),
            Arc::new(TestSnapshotSubscriptions::default()),
        );
        let (task, context) = reconciliation_task(&publisher);

        assert!(task.run_cycle(context.clone()).await.is_err());
        assert!(handle.acquire().is_err());
        *store.facts.lock().expect("facts lock") = Ok(facts(7, 7));
        task.run_cycle(context.clone()).await.expect("recover");
        assert_eq!(handle.revision(), Some(revision(7)));

        // 有效的持久回退也必须发布，不能用 revision 数值单调性掩盖竞争
        *store.facts.lock().expect("facts lock") = Ok(facts(6, 6));
        *store.current_revision.lock().expect("revision lock") = Ok(revision(6));
        task.run_cycle(context).await.expect("publish rollback");
        assert_eq!(handle.revision(), Some(revision(6)));
    });
}

#[test]
fn catalog_only_reconciliation_should_keep_snapshot_on_failure_and_retry_generation() {
    block_on(async {
        let catalog = Arc::new(TestCatalog::default());
        let store = Arc::new(TestSnapshotStore::new(Ok(scoped_facts(10, true))));
        let handle = RuntimeSnapshotHandle::default();
        let publisher = RuntimeSnapshotPublisher::new(
            Arc::new(catalog_compiler(store.clone(), catalog.clone())),
            handle.clone(),
            Arc::new(TestSnapshotSubscriptions::default()),
        );
        publisher.refresh().await.expect("initial snapshot");
        let frozen = handle.acquire().expect("frozen snapshot");
        let (task, context) = reconciliation_task(&publisher);
        task.run_cycle(context.clone()).await.expect("unchanged");
        assert_eq!(store.loads.load(Ordering::SeqCst), 1);
        assert!(Arc::ptr_eq(
            &frozen,
            &handle.acquire().expect("unchanged snapshot")
        ));

        catalog.generation.store(1, Ordering::SeqCst);
        *store.facts.lock().expect("facts lock") = Err(SnapshotStoreError::unavailable());
        assert!(task.run_cycle(context.clone()).await.is_err());
        assert!(Arc::ptr_eq(
            &frozen,
            &handle.acquire().expect("retained snapshot")
        ));
        *store.facts.lock().expect("facts lock") = Ok(scoped_facts(10, true));
        task.run_cycle(context)
            .await
            .expect("retry catalog refresh");
        let current = handle.acquire().expect("refreshed catalog");
        assert_eq!(current.revision(), revision(10));
        assert_eq!(
            current
                .provider_catalog_generations()
                .values()
                .copied()
                .collect::<Vec<_>>(),
            vec![ProviderCatalogGeneration::new(1)],
        );
        assert_eq!(
            frozen
                .provider_catalog_generations()
                .values()
                .copied()
                .collect::<Vec<_>>(),
            vec![ProviderCatalogGeneration::new(0)],
        );
    });
}

#[test]
fn catalog_failure_should_preserve_model_facts_without_restoring_revoked_accounts() {
    block_on(async {
        let catalog = Arc::new(TestCatalog::default());
        let provider = ProviderKind::new("audit").unwrap();
        let model = gateway_core::routing::PublicModelId::new("audit-model").unwrap();
        catalog.models.lock().unwrap().push(
            ProviderModelCapabilities::new(
                UpstreamModelId::new("audit-model").unwrap(),
                ModelCapabilities::new(
                    std::collections::BTreeSet::from([
                        gateway_core::operation::OperationKind::Generate,
                    ]),
                    Some(16_000),
                ),
            )
            .with_presentation(gateway_core::routing::ModelPresentation::new(
                Some("Audit model".to_owned()),
                None,
            ))
            .with_catalog_accounts(std::collections::BTreeSet::from([ProviderAccountId::new(
                "acct_audit_removed",
            )
            .unwrap()])),
        );
        let store = Arc::new(TestSnapshotStore::new(Ok(scoped_facts(10, true))));
        let handle = RuntimeSnapshotHandle::default();
        let publisher = RuntimeSnapshotPublisher::new(
            Arc::new(catalog_compiler(store.clone(), catalog.clone())),
            handle.clone(),
            Arc::new(TestSnapshotSubscriptions::default()),
        );
        publisher.refresh().await.unwrap();
        let initial = handle.acquire().unwrap();
        let initial_profiles = initial.public_model_profiles_for_provider(&provider);

        catalog.unavailable.store(true, Ordering::SeqCst);
        catalog.generation.store(1, Ordering::SeqCst);
        *store.facts.lock().unwrap() = Ok(scoped_facts(11, false));
        *store.current_revision.lock().unwrap() = Ok(revision(11));
        publisher.refresh().await.unwrap();

        let retained = handle.acquire().unwrap();
        assert_eq!(retained.revision(), revision(11));
        assert!(!removed_account_allowed(&retained));
        assert_eq!(
            retained.public_model_profiles_for_provider(&provider),
            initial_profiles
        );
        assert!(retained.contains_public_model_for_provider(&model, &provider));
        assert!(!retained.contains_public_model_for_provider(
            &gateway_core::routing::PublicModelId::new("unlisted-model").unwrap(),
            &provider,
        ));
        assert!(retained.public_models_for_scope(
            retained.client_policies().next().unwrap().account_scope(),
        ).is_empty());
        assert!(removed_account_allowed(&initial));
        assert_eq!(
            retained.provider_catalog_generations(),
            &catalog.catalog_generations()
        );

        // 上游恢复并明确撤回模型后，旧目录不能继续作为已知归属
        catalog.unavailable.store(false, Ordering::SeqCst);
        catalog.models.lock().unwrap().clear();
        catalog.generation.store(2, Ordering::SeqCst);
        let (task, context) = reconciliation_task(&publisher);
        task.run_cycle(context).await.unwrap();
        let refreshed = handle.acquire().unwrap();
        assert!(refreshed.public_models_for_provider(&provider).is_empty());
        assert!(!refreshed.contains_public_model_for_provider(&model, &provider));
        assert_eq!(
            refreshed.provider_catalog_generations(),
            &catalog.catalog_generations()
        );
    });
}

#[test]
fn dropping_inflight_refresh_should_release_publication_for_next_refresh() {
    block_on(async {
        let (release, gate) = oneshot::channel();
        let store = Arc::new(TestSnapshotStore::new(Ok(facts(11, 11))));
        *store.next_load.lock().expect("load gate lock") = Some(gate);
        let handle = RuntimeSnapshotHandle::new(empty_snapshot(9));
        let publisher = RuntimeSnapshotPublisher::new(
            Arc::new(compiler(store)),
            handle.clone(),
            Arc::new(TestSnapshotSubscriptions::default()),
        );
        let mut cancelled = Box::pin(publisher.refresh());
        assert!(futures::poll!(cancelled.as_mut()).is_pending());
        let mut next = Box::pin(publisher.refresh());
        assert!(futures::poll!(next.as_mut()).is_pending());
        drop(cancelled);
        assert!(release.send(Ok(facts(10, 10))).is_err());
        assert_eq!(next.await.expect("next refresh"), revision(11));
        assert_eq!(handle.revision(), Some(revision(11)));
    });
}

#[test]
fn notification_failure_keeps_the_committed_snapshot_and_allows_the_next_publish() {
    let (release, gate) = oneshot::channel();
    let store = Arc::new(TestSnapshotStore::new(Ok(facts(2, 2))));
    let handle = RuntimeSnapshotHandle::new(empty_snapshot(1));
    let subscriptions = Arc::new(TestSnapshotSubscriptions {
        next_publish: Mutex::new(Some(gate)),
        ..TestSnapshotSubscriptions::default()
    });
    let publisher = RuntimeSnapshotPublisher::new(
        Arc::new(compiler(store.clone())),
        handle.clone(),
        subscriptions.clone(),
    );
    release
        .send(Err(SnapshotSubscriptionError::unavailable()))
        .expect("fail the first notification");
    block_on(publisher.publish_committed(revision(2)));
    assert_eq!(handle.revision(), Some(revision(2)));

    *store.facts.lock().expect("facts lock") = Ok(facts(3, 3));
    block_on(publisher.publish_committed(revision(3)));
    assert_eq!(handle.revision(), Some(revision(3)));
    assert_eq!(
        *subscriptions.published.lock().expect("published lock"),
        vec![revision(3)],
    );
}

#[test]
fn pending_notification_should_not_block_next_local_refresh() {
    block_on(async {
        let (release, gate) = oneshot::channel();
        let store = Arc::new(TestSnapshotStore::new(Ok(facts(10, 10))));
        let handle = RuntimeSnapshotHandle::new(empty_snapshot(9));
        let subscriptions = Arc::new(TestSnapshotSubscriptions {
            next_publish: Mutex::new(Some(gate)),
            ..TestSnapshotSubscriptions::default()
        });
        let publisher = RuntimeSnapshotPublisher::new(
            Arc::new(compiler(store.clone())),
            handle.clone(),
            subscriptions,
        );
        let mut committed = publisher.publish_committed(revision(10));
        assert!(futures::poll!(committed.as_mut()).is_pending());
        assert_eq!(handle.revision(), Some(revision(10)));
        *store.facts.lock().expect("facts lock") = Ok(facts(11, 11));
        let mut next = Box::pin(publisher.refresh());
        assert_eq!(
            futures::poll!(next.as_mut()),
            std::task::Poll::Ready(Ok(revision(11))),
        );
        release.send(Ok(())).expect("release notification");
        committed.await;
        assert_eq!(handle.revision(), Some(revision(11)));
    });
}

fn reconciliation_task(
    publisher: &RuntimeSnapshotPublisher,
) -> (Box<dyn ScheduledTask>, WorkerCycleContext) {
    publisher
        .worker_contributions()
        .expect("workers")
        .into_iter()
        .find_map(|contribution| match contribution {
            WorkerContribution::Registration(registration) => match registration.runnable {
                WorkerRunnable::Scheduled { task, .. } => Some((
                    task,
                    WorkerCycleContext::new(registration.id, None, CancellationToken::new()),
                )),
                WorkerRunnable::Daemon { .. } => None,
            },
            WorkerContribution::Disabled { .. } => None,
        })
        .expect("reconciliation task")
}

#[derive(Default)]
struct TestCatalog {
    generation: AtomicU64,
    unavailable: AtomicBool,
    queries: AtomicUsize,
    next_query: Mutex<Option<oneshot::Receiver<()>>>,
    models: Mutex<Vec<ProviderModelCapabilities>>,
}

impl ProviderCatalogPort for TestCatalog {
    fn catalog_generations(&self) -> BTreeMap<ProviderKind, ProviderCatalogGeneration> {
        BTreeMap::from([(
            ProviderKind::new("audit").expect("provider"),
            ProviderCatalogGeneration::new(self.generation.load(Ordering::SeqCst)),
        )])
    }

    fn query_model_capabilities(
        &self,
        _: &ProviderKind,
    ) -> BoxFuture<'_, Result<Vec<ProviderModelCapabilities>, ProviderCatalogUnavailable>> {
        Box::pin(async move {
            self.queries.fetch_add(1, Ordering::SeqCst);
            let gate = self.next_query.lock().expect("catalog gate lock").take();
            if let Some(gate) = gate {
                gate.await.expect("release catalog query");
            }
            if self.unavailable.load(Ordering::SeqCst) {
                return Err(ProviderCatalogUnavailable);
            }
            Ok(self.models.lock().expect("models lock").clone())
        })
    }
}

fn catalog_compiler(
    store: Arc<dyn SnapshotStorePort>,
    catalog: Arc<TestCatalog>,
) -> RuntimeSnapshotCompiler {
    RuntimeSnapshotCompiler::new(store, catalog)
}

fn scoped_facts(value: u64, allow_removed: bool) -> SnapshotFacts {
    let group = AccountGroupId::new(format!("grp_{:032x}", 1)).expect("group");
    let keep = ProviderAccountId::new("acct_audit_keep").expect("kept account");
    let removed = ProviderAccountId::new("acct_audit_removed").expect("removed account");
    let mut memberships = vec![SnapshotAccountGroupMemberFacts::new(
        group.clone(),
        keep.clone(),
    )];
    if allow_removed {
        memberships.push(SnapshotAccountGroupMemberFacts::new(
            group.clone(),
            removed.clone(),
        ));
    }
    SnapshotFacts::new(
        revision(value),
        revision(value),
        SettingsValues::new(3, "smart", BTreeMap::new(), None, None),
        vec![SnapshotClientPolicyFacts::new(
            ClientApiKeyId::new("key_audit_synthetic").expect("key ID"),
            PlaintextClientApiKey::new("sk_audit_synthetic_not_a_real_key").expect("synthetic key"),
            vec![group.clone()],
            RateLimits::unlimited(),
        )],
        vec![SnapshotAccountGroupFacts::new(
            group,
            "Synthetic group".to_owned(),
            true,
        )],
        vec![
            SnapshotProviderAccountFacts::new(keep, "audit"),
            SnapshotProviderAccountFacts::new(removed, "audit"),
        ],
        memberships,
    )
}

fn removed_account_allowed(snapshot: &RuntimeSnapshot) -> bool {
    snapshot
        .client_policies()
        .next()
        .expect("client policy")
        .account_scope()
        .allows(&ProviderAccountId::new("acct_audit_removed").expect("removed account"))
}

fn facts(config_revision: u64, observed_current_revision: u64) -> SnapshotFacts {
    SnapshotFacts::new(
        revision(config_revision),
        revision(observed_current_revision),
        SettingsValues::new(
            3,
            "smart",
            BTreeMap::from([("public-model".to_owned(), "upstream-model".to_owned())]),
            None,
            None,
        ),
        vec![SnapshotClientPolicyFacts::new(
            ClientApiKeyId::new("key_one").expect("key ID"),
            PlaintextClientApiKey::new("sk_test").expect("plaintext key"),
            Vec::new(),
            RateLimits::unlimited(),
        )],
        Vec::<SnapshotAccountGroupFacts>::new(),
        Vec::<SnapshotProviderAccountFacts>::new(),
        Vec::<SnapshotAccountGroupMemberFacts>::new(),
    )
}

fn compiler(store: Arc<dyn SnapshotStorePort>) -> RuntimeSnapshotCompiler {
    catalog_compiler(store, Arc::new(TestCatalog::default()))
}

fn empty_snapshot(value: u64) -> RuntimeSnapshot {
    RuntimeSnapshot::new(
        revision(value),
        gateway_core::settings::SettingsValues::new(1, "smart", Default::default(), None, None),
        Vec::new(),
        Vec::new(),
        Vec::new(),
    )
    .expect("empty snapshot")
}

fn revision(value: u64) -> ConfigRevision {
    ConfigRevision::new(value).expect("positive revision")
}
