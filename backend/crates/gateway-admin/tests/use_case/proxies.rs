//! 账号出站代理管理、占用释放与探测结果的用例测试

use async_trait::async_trait;
use gateway_admin::{
    model::{BatchResult, MutationContext, Revision, proxies::*},
    ports::{
        proxy::{PROXY_ARTIFACT, ProbeRoute, ProxyProbe, ProxyStore},
        store::{AdminStoreError, AdminStoreErrorKind, AdminStoreResult, DeleteResults},
    },
};
use gateway_core::account::{OutboundProxy, ProviderAccountId};

#[derive(Default)]
pub(super) struct TestProxies {
    pub events: Option<super::accounts::EventLog>,
    create_batches: std::sync::Mutex<Vec<Vec<NewProxy>>>,
    pub accounts: Option<Vec<ProxyAccountRef>>,
    pub record: Option<ProxyRecord>,
    pub records: Vec<ProxyRecord>,
}

struct ImportGuard(super::accounts::EventLog);

impl gateway_admin::ports::proxy::ProxyImportGuard for ImportGuard {}

impl Drop for ImportGuard {
    fn drop(&mut self) {
        self.0.lock().unwrap().push("proxy.release");
    }
}

#[async_trait]
impl ProxyStore for TestProxies {
    async fn remove_account(
        &self,
        _: &str,
        _: &ProviderAccountId,
        _: &MutationContext,
    ) -> AdminStoreResult<Revision> {
        Err(super::unavailable("proxy"))
    }

    async fn test_targets(
        &self,
    ) -> gateway_admin::ports::store::AdminStoreResult<
        gateway_admin::model::proxies::ProxyTestTargets,
    > {
        unreachable!()
    }
    async fn replace_test_targets(
        &self,
        _: &gateway_admin::model::proxies::ProxyTestTargets,
        _: &gateway_admin::model::MutationContext,
    ) -> gateway_admin::ports::store::AdminStoreResult<gateway_admin::model::Revision> {
        unreachable!()
    }
    async fn reserve_import(
        &self,
        id: &str,
    ) -> AdminStoreResult<gateway_admin::ports::proxy::ProxyImportReservation> {
        let events = self
            .events
            .as_ref()
            .ok_or_else(|| super::unavailable("proxy"))?;
        events.lock().unwrap().push("proxy.reserve");
        Ok(gateway_admin::ports::proxy::ProxyImportReservation {
            binding: ImportProxyBinding {
                id: id.to_owned(),
                proxy: OutboundProxy::parse("http://127.0.0.1:8080").unwrap(),
            },
            guard: Box::new(ImportGuard(events.clone())),
        })
    }
    async fn list(&self, query: ProxyListQuery) -> AdminStoreResult<ProxyPage> {
        Ok(ProxyPage {
            items: self.records.clone(),
            total: self.records.len() as u64,
            page: query.page,
            page_size: query.page_size.get(),
        })
    }
    async fn list_accounts(
        &self,
        query: ProxyAccountListQuery,
    ) -> AdminStoreResult<ProxyAccountPage> {
        let items = self
            .accounts
            .clone()
            .ok_or_else(|| super::unavailable("proxy"))?;
        Ok(ProxyAccountPage {
            total: items.len() as u64,
            items,
            page: query.page,
            page_size: query.page_size.get(),
        })
    }
    async fn get(&self, id: &str) -> AdminStoreResult<ProxyRecord> {
        self.record
            .clone()
            .filter(|record| record.id == id)
            .or_else(|| self.records.iter().find(|record| record.id == id).cloned())
            .ok_or_else(|| super::unavailable("proxy"))
    }
    async fn create(
        &self,
        commands: Vec<NewProxy>,
        _: &MutationContext,
    ) -> AdminStoreResult<Vec<AdminStoreResult<ProxyMutation>>> {
        self.create_batches.lock().unwrap().push(commands);
        Err(super::unavailable("proxy"))
    }
    async fn update(&self, _: UpdateProxy, _: &MutationContext) -> AdminStoreResult<ProxyMutation> {
        Err(super::unavailable("proxy"))
    }
    async fn delete(
        &self,
        commands: Vec<DeleteProxy>,
        _: &MutationContext,
    ) -> AdminStoreResult<DeleteResults> {
        if let Some(events) = &self.events {
            events.lock().unwrap().push("proxy.delete");
        }
        let revision = Revision::new(2).unwrap();
        commands
            .into_iter()
            .map(|command| {
                let result = match command.id.as_str() {
                    "plugin_bound" => Err(AdminStoreError::new(
                        AdminStoreErrorKind::Conflict,
                        PROXY_ARTIFACT,
                        "private conflict detail",
                    )),
                    "unavailable" => return Err(super::unavailable("proxy")),
                    _ => {
                        assert!(self.records.iter().any(|record| {
                            record.id == command.id && record.revision == command.revision
                        }));
                        Ok(revision)
                    }
                };
                Ok(BatchResult::Completed(result))
            })
            .collect()
    }
    async fn record_test(
        &self,
        id: &str,
        _: Revision,
        result: ProxyTestResult,
        _: &MutationContext,
    ) -> AdminStoreResult<ProxyMutation> {
        let mut record = self.get(id).await?;
        record.last_test = Some(result);
        Ok(ProxyMutation {
            config_revision: record.revision,
            record,
        })
    }
}

#[tokio::test]
async fn plugin_proxy_resolution_requires_enabled_configuration_without_account_or_probe() {
    use gateway_admin::model::{AdminErrorKind, PageSize};
    use std::sync::Arc;

    let now = chrono::Utc::now();
    let records: Vec<_> = [true, false]
        .into_iter()
        .map(|enabled| ProxyRecord {
            id: format!("proxy_{enabled}"),
            name: "Login".into(),
            proxy: OutboundProxy::parse("http://user:secret@127.0.0.1:8080").unwrap(),
            revision: Revision::new(1).unwrap(),
            enabled,
            disabled_policy: Default::default(),
            auto_location: false,
            location: None,
            detected_location: None,
            account_count: 0,
            last_test_at: Some(now),
            last_test: Some(ProxyTestResult {
                location: Default::default(),
                success: false,
                latency_ms: 1,
                exit_ip: None,
                exit_ipv4: None,
                exit_ipv6: None,
                message: "fixture failure".into(),
            }),
            created_at: now,
            updated_at: now,
        })
        .collect();
    let access = gateway_admin::initialize_plugin_proxies(Arc::new(TestProxies {
        records: records.clone(),
        ..Default::default()
    }));
    assert_eq!(
        access.resolve("proxy_true").await.unwrap(),
        records[0].proxy
    );
    assert_eq!(
        access.resolve("proxy_false").await.unwrap_err().kind(),
        AdminErrorKind::Invalid
    );
    assert!(access.resolve("missing").await.is_err());
    for id in ["", "bad\n", &"x".repeat(129)] {
        assert_eq!(
            access.resolve(id).await.unwrap_err().kind(),
            AdminErrorKind::Invalid
        );
    }
    let query = || ProxyListQuery {
        page: 1,
        page_size: PageSize::new(10).unwrap(),
        search: String::new(),
    };
    let page = access.list(query()).await.unwrap();
    assert_eq!(page.items.len(), 2);
    assert!(!page.items[1].enabled);
    for invalid in [
        ProxyListQuery { page: 0, ..query() },
        ProxyListQuery {
            search: "bad\n".into(),
            ..query()
        },
    ] {
        assert_eq!(
            access.list(invalid).await.unwrap_err().kind(),
            AdminErrorKind::Invalid
        );
    }
}

#[async_trait]
impl ProxyProbe for TestProxies {
    async fn test_target(
        &self,
        _: &gateway_core::account::OutboundProxy,
        _: &str,
    ) -> gateway_admin::model::proxies::TargetProbeResult {
        unreachable!()
    }

    async fn test(&self, _: ProbeRoute<'_>, _: bool) -> ProxyTestResult {
        panic!("unexpected proxy probe")
    }
}

#[tokio::test]
async fn authorization_uses_selected_proxy_regardless_of_probe_status() {
    use super::accounts::{FakeAccountStore, FakeProviderAdmin, context, events, recorded};
    use gateway_admin::model::provider_credentials::StartAuthorization;
    use std::sync::Arc;

    for kind in ["openai", "xai"] {
        for probe_success in [None, Some(false), Some(true)] {
            let events = events();
            let now = chrono::Utc::now();
            let services = super::AdminHarness::new()
                .provider(FakeProviderAdmin::new(kind, events.clone()))
                .accounts(FakeAccountStore::new(kind, events.clone()))
                .proxies(Arc::new(TestProxies {
                    record: Some(ProxyRecord {
                        enabled: true,
                        disabled_policy: Default::default(),
                        auto_location: false,
                        detected_location: None,
                        location: None,
                        id: "proxy_oauth".to_owned(),
                        name: "授权出口".to_owned(),
                        proxy: OutboundProxy::parse("http://127.0.0.1:8080").unwrap(),
                        revision: Revision::new(1).unwrap(),
                        account_count: 0,
                        last_test_at: probe_success.map(|_| now),
                        last_test: probe_success.map(|success| ProxyTestResult {
                            location: Default::default(),
                            success,
                            latency_ms: 10,
                            exit_ip: None,
                            exit_ipv4: None,
                            exit_ipv6: None,
                            message: "出口探测结果".to_owned(),
                        }),
                        created_at: now,
                        updated_at: now,
                    }),
                    ..Default::default()
                }))
                .build()
                .await;
            let command = StartAuthorization {
                outbound_proxy: Some(AccountProxySelection::Saved("proxy_oauth".to_owned())),
                context: context("oauth-proxy-status"),
                name: "授权账号".to_owned(),
                reauthorization: None,
            };
            let result = if kind == "openai" {
                services
                    .credentials()
                    .for_provider(&gateway_core::routing::ProviderKind::new("openai").unwrap())
                    .unwrap()
                    .start_authorization(command)
                    .await
            } else {
                services
                    .credentials()
                    .for_provider(&gateway_core::routing::ProviderKind::new("xai").unwrap())
                    .unwrap()
                    .start_authorization(command)
                    .await
            };
            assert!(result.is_ok(), "{kind}, {probe_success:?}: {result:?}");
            assert_eq!(recorded(&events), ["provider.start_authorization"]);
        }
    }
}

#[tokio::test]
async fn linked_accounts_share_plan_resolution_and_only_read_cached_quota() {
    use super::accounts::{FakeProviderAdmin, events};
    use gateway_admin::model::{PageSize, provider_credentials::ProviderQuota};
    use std::sync::Arc;

    for (kind, stored, cached, description, expected, display) in [
        (
            "openai",
            None,
            Some("free"),
            None,
            Some("free"),
            Some("openai display: free"),
        ),
        (
            "openai",
            Some("unknown"),
            Some("free"),
            None,
            Some("free"),
            Some("openai display: free"),
        ),
        (
            "openai",
            Some("plus"),
            Some("free"),
            None,
            Some("plus"),
            Some("openai display: plus"),
        ),
        ("openai", None, None, None, None, None),
        (
            "antigravity",
            Some("g1-ultra-tier"),
            Some("g1-ultra-tier"),
            Some("Ultra subscription"),
            Some("g1-ultra-tier"),
            Some("Ultra subscription"),
        ),
        (
            "antigravity",
            None,
            None,
            Some("Subscription without an ID"),
            None,
            Some("Subscription without an ID"),
        ),
    ] {
        let provider = FakeProviderAdmin::new(kind, events());
        provider.set_quota(ProviderQuota {
            shift_usage: None,
            paused_windows: Vec::new(),
            upstream: None,
            credits: None,
            plan_type: cached.map(str::to_owned),
            plan_type_display: description.map(str::to_owned),
            observed_at: None,
            refresh_token_expires_at: None,
            windows: vec![],
            weekly_recovery_pending: false,
            limit_reached: false,
            provider_data: None,
        });
        let services = super::AdminHarness::new()
            .provider(provider.clone())
            .proxies(Arc::new(TestProxies {
                accounts: Some(vec![ProxyAccountRef {
                    platform_icon: None,
                    upstream: None,
                    id: "acct_plan".to_owned(),
                    name: "套餐测试".to_owned(),
                    email: None,
                    provider_kind: kind.to_owned(),
                    authentication_kind: "oauth".to_owned(),
                    plan_type: stored.map(str::to_owned),
                    plan_type_display: None,
                    groups: vec![],
                    enabled: true,
                }]),
                ..Default::default()
            }))
            .build()
            .await;
        let result = services
            .proxies()
            .list_accounts(ProxyAccountListQuery {
                proxy_id: "proxy_plan".to_owned(),
                page: 1,
                page_size: PageSize::new(20).unwrap(),
                search: String::new(),
            })
            .await
            .unwrap();
        assert_eq!(result.items[0].plan_type.as_deref(), expected);
        assert_eq!(result.items[0].plan_type_display.as_deref(), display);
        let requests = provider.quota_requests();
        assert_eq!(requests.len(), usize::from(stored != Some("plus")));
        assert!(requests.iter().all(|request| !request.refresh));
    }
}

#[tokio::test]
async fn credential_import_keeps_proxy_reserved_until_commit_and_releases_on_errors() {
    use super::accounts::{
        FakeAccountStore, FakeProviderAdmin, context, document, events, recorded,
    };
    use gateway_admin::model::provider_credentials::ImportCredentials;
    use gateway_admin::ports::provider::ProviderAdminErrorKind;
    use std::sync::Arc;

    for kind in ["openai", "xai"] {
        for failure in [None, Some("prepare"), Some("commit")] {
            let events = events();
            let provider = FakeProviderAdmin::new(kind, events.clone());
            let store = FakeAccountStore::new(kind, events.clone());
            if failure == Some("prepare") {
                provider.fail_next(ProviderAdminErrorKind::Unavailable);
            }
            if failure == Some("commit") {
                store.fail_next_commit();
            }
            let services = super::AdminHarness::new()
                .provider(provider)
                .accounts(store)
                .proxies(Arc::new(TestProxies {
                    events: Some(events.clone()),
                    ..Default::default()
                }))
                .build()
                .await;
            let command = ImportCredentials {
                outbound_proxy_id: Some("proxy_import".to_owned()),
                settings: None,
                context: context("reserved-import"),
                document: document(),
            };
            let result = if kind == "openai" {
                services
                    .credentials()
                    .for_provider(&gateway_core::routing::ProviderKind::new("openai").unwrap())
                    .unwrap()
                    .import_document(command)
                    .await
            } else {
                services
                    .credentials()
                    .for_provider(&gateway_core::routing::ProviderKind::new("xai").unwrap())
                    .unwrap()
                    .import_document(command)
                    .await
            };
            assert_eq!(result.is_err(), failure.is_some());
            let events = recorded(&events);
            let expected = if failure == Some("prepare") {
                vec!["proxy.reserve", "provider.prepare_import", "proxy.release"]
            } else {
                vec![
                    "proxy.reserve",
                    "provider.prepare_import",
                    "store.commit_import",
                    "proxy.release",
                ]
            };
            assert_eq!(&events[..expected.len()], expected);
        }
    }
}

#[tokio::test]
async fn batch_create_sends_valid_commands_once_and_aborts_without_publishing_on_store_failure() {
    use super::accounts::{RecordingAccountPublication, context, events, recorded};
    use gateway_admin::model::AdminErrorKind;
    use std::sync::Arc;

    let events = events();
    let store = Arc::new(TestProxies::default());
    let services = super::AdminHarness::new()
        .proxies(store.clone())
        .snapshot(Arc::new(RecordingAccountPublication(events.clone())))
        .build()
        .await;
    let commands = ["First", " ", "Second"]
        .into_iter()
        .enumerate()
        .map(|(index, name)| {
            Ok(NewProxy {
                name: name.to_owned(),
                proxy: OutboundProxy::parse(&format!("http://proxy-{index}.example:8080")).unwrap(),
                auto_location: false,
                location: None,
                test: None,
            })
        })
        .collect();
    let error = services
        .proxies()
        .create_batch(commands, true, &context("batch-create"))
        .await
        .unwrap_err();
    assert_eq!(error.kind(), AdminErrorKind::Unavailable);
    let batches = store.create_batches.lock().unwrap();
    assert_eq!(batches.len(), 1);
    assert!(
        batches[0]
            .iter()
            .map(|command| command.name.as_str())
            .eq(["First", "Second"])
    );
    assert!(recorded(&events).is_empty());
}

struct GatedProxyProbe {
    started: tokio::sync::mpsc::UnboundedSender<()>,
    release: tokio::sync::Semaphore,
    active: std::sync::atomic::AtomicUsize,
}

struct ActiveProbe<'a>(&'a std::sync::atomic::AtomicUsize);
impl Drop for ActiveProbe<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

#[async_trait]
impl ProxyProbe for GatedProxyProbe {
    async fn test_target(
        &self,
        _: &gateway_core::account::OutboundProxy,
        _: &str,
    ) -> gateway_admin::model::proxies::TargetProbeResult {
        unreachable!()
    }

    async fn test(&self, _: ProbeRoute<'_>, _: bool) -> ProxyTestResult {
        self.active
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let _active = ActiveProbe(&self.active);
        self.started.send(()).unwrap();
        self.release.acquire().await.unwrap().forget();
        ProxyTestResult {
            location: Default::default(),
            success: true,
            latency_ms: 1,
            exit_ip: None,
            exit_ipv4: None,
            exit_ipv6: None,
            message: "ok".to_owned(),
        }
    }
}

fn proxy_records() -> Vec<ProxyRecord> {
    let now = chrono::Utc::now();
    (0..4)
        .map(|i| ProxyRecord {
            id: format!("proxy_{i}"),
            name: format!("Proxy {i}"),
            proxy: OutboundProxy::parse("http://proxy.example:8080").unwrap(),
            revision: Revision::new(1).unwrap(),
            enabled: true,
            disabled_policy: Default::default(),
            auto_location: false,
            location: None,
            detected_location: None,
            account_count: 0,
            last_test_at: None,
            last_test: None,
            created_at: now,
            updated_at: now,
        })
        .collect()
}

async fn deletion_fixture() -> (gateway_admin::AdminServices, super::accounts::EventLog) {
    use super::accounts::{RecordingAccountPublication, events};
    use std::sync::Arc;
    let events = events();
    let services = super::AdminHarness::new()
        .proxies(Arc::new(TestProxies {
            events: Some(events.clone()),
            records: proxy_records(),
            ..Default::default()
        }))
        .snapshot(Arc::new(RecordingAccountPublication(events.clone())))
        .build()
        .await;
    (services, events)
}

fn delete_proxy(id: &str) -> DeleteProxy {
    DeleteProxy {
        id: id.to_owned(),
        revision: Revision::new(1).unwrap(),
    }
}

#[tokio::test]
async fn batch_delete_submits_valid_commands_once_and_restores_input_order() {
    use super::accounts::{context, recorded};
    use gateway_admin::model::{AdminErrorKind, problem::InputError};

    let (services, events) = deletion_fixture().await;
    let commands = vec![
        Err(InputError::ProxyRevisionInvalid.into()),
        Ok(delete_proxy("plugin_bound")),
        Ok(delete_proxy("proxy_0")),
        Ok(delete_proxy("")),
        Ok(delete_proxy("proxy_1")),
    ];
    let results = services
        .proxies()
        .delete_batch(commands, &context("batch-delete"))
        .await
        .unwrap();
    let [
        BatchResult::Completed(Err(decode)),
        BatchResult::Completed(Err(conflict)),
        BatchResult::Completed(Ok(first)),
        BatchResult::Completed(Err(invalid_id)),
        BatchResult::Completed(Ok(last)),
    ] = results.as_slice()
    else {
        panic!("unexpected batch results: {results:?}");
    };
    assert_eq!(first.get(), 2);
    assert_eq!(first, last);
    assert_eq!(
        decode.problem().type_uri,
        "/problems/input/proxy-revision-invalid"
    );
    assert_eq!(invalid_id.problem().type_uri, "/problems/proxy/id-invalid");
    assert_eq!(conflict.kind(), AdminErrorKind::Conflict);
    assert_eq!(
        conflict.problem().type_uri,
        "/problems/proxy/artifact-reference"
    );
    assert!(
        !serde_json::to_string(conflict.problem())
            .unwrap()
            .contains("private conflict detail")
    );
    assert_eq!(
        recorded(&events),
        ["proxy.delete", "snapshot.publish_committed"]
    );
}

#[tokio::test]
async fn batch_delete_rejects_invalid_ids_without_calling_the_store() {
    use super::accounts::{context, recorded};
    use gateway_admin::model::AdminErrorKind;

    let (services, events) = deletion_fixture().await;
    let results = services
        .proxies()
        .delete_batch(vec![Ok(delete_proxy(""))], &context("invalid-delete"))
        .await
        .unwrap();
    assert!(
        matches!(results.as_slice(), [BatchResult::Completed(Err(error))] if error.kind() == AdminErrorKind::Invalid)
    );
    assert!(recorded(&events).is_empty());
}

#[tokio::test]
async fn batch_delete_without_success_does_not_publish_a_revision() {
    use super::accounts::{context, recorded};
    use gateway_admin::model::AdminErrorKind;

    let (services, events) = deletion_fixture().await;
    let results = services
        .proxies()
        .delete_batch(
            vec![Ok(delete_proxy("plugin_bound"))],
            &context("conflict-delete"),
        )
        .await
        .unwrap();
    assert!(
        matches!(results.as_slice(), [BatchResult::Completed(Err(error))] if error.kind() == AdminErrorKind::Conflict)
    );
    assert_eq!(recorded(&events), ["proxy.delete"]);
}

#[tokio::test]
async fn batch_delete_store_failure_aborts_the_batch_without_publishing() {
    use super::accounts::{context, recorded};
    use gateway_admin::model::AdminErrorKind;

    let (services, events) = deletion_fixture().await;
    let commands = ["proxy_0", "unavailable", "proxy_1"]
        .map(|id| Ok(delete_proxy(id)))
        .into();
    let error = services
        .proxies()
        .delete_batch(commands, &context("failed-delete"))
        .await
        .unwrap_err();
    assert_eq!(error.kind(), AdminErrorKind::Unavailable);
    assert_eq!(recorded(&events), ["proxy.delete"]);
}

#[tokio::test]
async fn batch_tests_share_capacity_preserve_order_and_release_slots_on_cancellation() {
    use super::accounts::context;
    use std::sync::{Arc, atomic::Ordering};
    let (started, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    let probe = Arc::new(GatedProxyProbe {
        started,
        release: tokio::sync::Semaphore::new(0),
        active: Default::default(),
    });
    let records = proxy_records();
    let mut harness = super::AdminHarness::new().proxies(Arc::new(TestProxies {
        records,
        ..Default::default()
    }));
    harness.proxy_probe = probe.clone();
    let services = harness.build().await;
    let commands = || {
        (0..4)
            .map(|i| {
                Ok(TestProxy {
                    id: format!("proxy_{i}"),
                    revision: Revision::new(1).unwrap(),
                    detect_location: true,
                })
            })
            .collect()
    };
    let context = context("batch-test");
    let mut batch = Box::pin(services.proxies().test_batch(commands(), &context));
    tokio::select! {
        _ = &mut batch => panic!("batch finished before probes were released"),
        _ = async { receiver.recv().await.unwrap(); receiver.recv().await.unwrap(); } => {}
    }
    assert_eq!(probe.active.load(Ordering::Relaxed), 2);
    let mut single_a = Box::pin(services.proxies().probe(ProbeRoute::Direct, false));
    let mut single_b = Box::pin(services.proxies().probe(ProbeRoute::Direct, false));
    tokio::select! {
        _ = &mut batch => panic!("batch unexpectedly finished"),
        _ = &mut single_a => panic!("single probe unexpectedly finished"),
        _ = &mut single_b => panic!("single probe unexpectedly finished"),
        _ = async { receiver.recv().await.unwrap(); receiver.recv().await.unwrap(); } => {}
    }
    assert_eq!(probe.active.load(Ordering::Relaxed), 4);
    assert_eq!(
        services
            .proxies()
            .probe(ProbeRoute::Direct, false)
            .await
            .unwrap_err()
            .kind(),
        gateway_admin::model::AdminErrorKind::RateLimited
    );
    drop((batch, single_a, single_b));
    assert_eq!(probe.active.load(Ordering::Relaxed), 0);
    probe.release.add_permits(4);
    let results = services
        .proxies()
        .test_batch(commands(), &context)
        .await
        .unwrap();
    for (index, result) in results.into_iter().enumerate() {
        let BatchResult::Completed(Ok(record)) = result else {
            panic!("probe failed after cancellation")
        };
        assert_eq!(record.id, format!("proxy_{index}"));
        assert!(record.last_test.unwrap().success);
    }
    assert_eq!(probe.active.load(Ordering::Relaxed), 0);
}
