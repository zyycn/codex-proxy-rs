//! 互联发现结果的持久恢复、连接失效、手动重查与临时失败退避

use super::*;
use gateway_admin::PeerUpstreamBundle;
use gateway_core::task::WorkerRegistration;

#[tokio::test]
async fn paused_peer_keeps_saved_quota_while_manually_disabled_peer_hides_it() {
    let (bundle, accounts, transport, id) = fixture(None);
    let service = bundle.service();
    let observed = service.refresh_quota(&id).await.unwrap();
    assert!(!observed.windows.is_empty());

    let enabled = accounts.accounts.lock().unwrap()[0].clone();
    let paused = enabled.clone().with_proxy_paused(true);
    accounts.accounts.lock().unwrap()[0] = paused.clone();
    service.account_changed(&id).await.unwrap();
    assert_eq!(
        service.read_quota(&id).await.unwrap().unwrap().windows,
        observed.windows
    );
    assert!(
        bundle
            .scheduling_source()
            .signal(&paused, None, SystemTime::now())
            .is_none()
    );
    assert_eq!(
        service.refresh_quota(&id).await.unwrap_err().kind(),
        gateway_admin::ports::provider::ProviderAdminErrorKind::Conflict
    );

    accounts.accounts.lock().unwrap()[0] = enabled.clone().with_account_facts(
        false,
        CredentialState::Ready,
        QuotaState::unknown(),
        None,
        None,
    );
    service.account_changed(&id).await.unwrap();
    assert!(service.read_summary(&id).await.unwrap().is_none());
    assert!(service.read_quota(&id).await.unwrap().is_none());
    let error = service.refresh_quota(&id).await.unwrap_err();
    assert_eq!(
        error.kind(),
        gateway_admin::ports::provider::ProviderAdminErrorKind::Conflict
    );

    accounts.accounts.lock().unwrap()[0] = enabled;
    service.account_changed(&id).await.unwrap();
    assert_eq!(
        service.read_quota(&id).await.unwrap().unwrap().windows,
        observed.windows
    );
    assert_eq!(transport.requests.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn unsupported_detection_survives_restart_until_manual_rediscovery() {
    let (mut bundle, accounts, transport, id) = fixture(Some(http_failure(404)));
    // 入库后的首查与手动刷新使用同一入口，不支持协议也是可保存的正常发现结果
    let initial = bundle.service().refresh_quota(&id).await.unwrap();
    assert!(!initial.upstream.unwrap().discovered);
    let first_worker = worker(&mut bundle);
    tokio::time::advance(Duration::from_secs(86400)).await;
    cycle(&first_worker).await;
    assert_eq!(transport.requests.load(Ordering::SeqCst), 1);
    drop(first_worker);
    drop(bundle);

    let mut restarted = initialize(accounts, transport.clone());
    let info = restarted
        .service()
        .read_quota(&id)
        .await
        .unwrap()
        .unwrap()
        .upstream
        .unwrap();
    assert!(!info.discovered);
    assert_eq!(info.last_error.as_deref(), Some("unsupported"));
    let resumed_worker = worker(&mut restarted);
    cycle(&resumed_worker).await;
    tokio::time::advance(Duration::from_secs(86400)).await;
    cycle(&resumed_worker).await;
    assert_eq!(transport.requests.load(Ordering::SeqCst), 1);
    let summary = restarted
        .service()
        .read_summary(&id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        summary.upstream.unwrap().last_error.as_deref(),
        Some("unsupported")
    );

    *transport.failure.lock().unwrap() = None;
    let discovered = restarted.service().refresh_quota(&id).await.unwrap();
    assert!(discovered.upstream.unwrap().discovered);
    assert_eq!(transport.requests.load(Ordering::SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn healthy_peer_refresh_requires_generation_after_an_aged_local_snapshot() {
    let (mut bundle, accounts, transport, id) = fixture(None);
    cycle(&worker(&mut bundle)).await;
    let initial = accounts.records.lock().unwrap()[&id].observed_at;

    let mut restarted = initialize(accounts.clone(), transport.clone());
    let worker = worker(&mut restarted);
    accounts
        .last_generation
        .lock()
        .unwrap()
        .insert(id.clone(), initial + Duration::from_secs(1));
    cycle(&worker).await;
    assert_eq!(transport.requests.load(Ordering::SeqCst), 1);
    assert!(
        restarted
            .scheduling_source()
            .is_peer(&accounts.accounts.lock().unwrap()[0])
    );

    let old = initial - Duration::from_secs(600);
    accounts
        .records
        .lock()
        .unwrap()
        .get_mut(&id)
        .unwrap()
        .observed_at = old;
    accounts
        .last_generation
        .lock()
        .unwrap()
        .insert(id.clone(), old);
    cycle(&worker).await;
    assert_eq!(transport.requests.load(Ordering::SeqCst), 1);

    accounts
        .last_generation
        .lock()
        .unwrap()
        .insert(id.clone(), old + Duration::from_secs(1));
    cycle(&worker).await;
    tokio::time::advance(Duration::from_secs(600)).await;
    cycle(&worker).await;
    assert_eq!(transport.requests.load(Ordering::SeqCst), 2);
    restarted.service().refresh_quota(&id).await.unwrap();
    assert_eq!(transport.requests.load(Ordering::SeqCst), 3);
}

#[tokio::test(start_paused = true)]
async fn exhausted_peer_rechecks_at_reset_or_after_five_minutes_without_usage() {
    let (mut bundle, accounts, transport, id) = fixture(None);
    let worker = worker(&mut bundle);
    cycle(&worker).await;
    let now = SystemTime::now();
    let old = now - Duration::from_secs(600);
    let account = accounts.accounts.lock().unwrap()[0].clone();
    for (exhausted_at, reset_at, expected) in [
        (old, Some(now + Duration::from_secs(600)), 1),
        (old, Some(now), 2),
        (now, None, 2),
        (old, None, 3),
    ] {
        accounts
            .records
            .lock()
            .unwrap()
            .get_mut(&id)
            .unwrap()
            .observed_at = old;
        accounts.accounts.lock().unwrap()[0] = account.clone().with_account_facts(
            true,
            CredentialState::Ready,
            QuotaState::exhausted(QuotaEvidence::ProviderDenied, exhausted_at, reset_at),
            None,
            None,
        );
        tokio::time::advance(Duration::from_secs(30)).await;
        cycle(&worker).await;
        assert_eq!(transport.requests.load(Ordering::SeqCst), expected);
    }
}

#[tokio::test(start_paused = true)]
async fn unsupported_detection_keeps_manual_refresh_throttling() {
    for (retry_after, delay) in [(None, 15), (Some(90), 90), (Some(100000), 86400)] {
        let (bundle, _, transport, id) = fixture(Some(PeerFetchFailure::Http {
            status: 404,
            retry_after: retry_after.map(Duration::from_secs),
            body: Vec::new(),
        }));
        bundle.service().refresh_quota(&id).await.unwrap();
        let delay = Duration::from_secs(delay);
        tokio::time::advance(delay - Duration::from_secs(1)).await;
        bundle.service().refresh_quota(&id).await.unwrap();
        assert_eq!(transport.requests.load(Ordering::SeqCst), 1);
        tokio::time::advance(Duration::from_secs(1)).await;
        *transport.failure.lock().unwrap() = None;
        assert!(
            bundle
                .service()
                .refresh_quota(&id)
                .await
                .unwrap()
                .upstream
                .unwrap()
                .discovered
        );
        assert_eq!(transport.requests.load(Ordering::SeqCst), 2);
    }
}

#[tokio::test(start_paused = true)]
async fn ordinary_edits_keep_detection_but_proxy_and_credential_changes_reprobe() {
    let (mut bundle, accounts, transport, id) = fixture(Some(http_failure(404)));
    let worker = worker(&mut bundle);
    // 无识别记录的存量账号由周期任务补查
    cycle(&worker).await;
    let initial = accounts.accounts.lock().unwrap()[0].clone();
    let edited = initial.clone().with_notes(Some("修改备注".into()));
    *accounts.accounts.lock().unwrap() = vec![edited.clone()];
    bundle.service().account_changed(&id).await.unwrap();
    tokio::time::advance(Duration::from_secs(86400)).await;
    cycle(&worker).await;
    assert_eq!(transport.requests.load(Ordering::SeqCst), 1);

    let reconnected = edited.with_outbound_proxy(Some(
        OutboundProxy::parse("http://proxy.invalid:8080").unwrap(),
    ));
    *accounts.accounts.lock().unwrap() = vec![reconnected.clone()];
    bundle.service().account_changed(&id).await.unwrap();
    cycle(&worker).await;
    assert_eq!(transport.requests.load(Ordering::SeqCst), 2);

    let replaced = ProviderAccount::new(
        id.clone(),
        initial.provider().clone(),
        "new credential".into(),
        None,
        "peer_test".into(),
        CredentialRevision::new(2).unwrap(),
        None,
    )
    .with_outbound_proxy(reconnected.outbound_proxy().cloned())
    .with_account_facts(
        true,
        CredentialState::Ready,
        QuotaState::unknown(),
        None,
        None,
    );
    *accounts.accounts.lock().unwrap() = vec![replaced];
    bundle.service().account_changed(&id).await.unwrap();
    cycle(&worker).await;
    assert_eq!(transport.requests.load(Ordering::SeqCst), 3);
}

#[tokio::test(start_paused = true)]
async fn uncertain_discovery_failures_retry_without_becoming_unsupported() {
    for (response, failure) in [
        (http_failure(401), UpstreamInfoFailure::Unauthorized),
        (
            PeerFetchFailure::Unavailable,
            UpstreamInfoFailure::Unavailable,
        ),
        (http_failure(429), UpstreamInfoFailure::RateLimited),
        (
            PeerFetchFailure::ResponseTooLarge,
            UpstreamInfoFailure::InvalidResponse,
        ),
    ] {
        let (mut bundle, _, transport, id) = fixture(Some(response));
        let worker = worker(&mut bundle);
        cycle(&worker).await;
        let info = bundle
            .service()
            .read_quota(&id)
            .await
            .unwrap()
            .unwrap()
            .upstream
            .unwrap();
        assert_eq!(info.last_error.as_deref(), Some(failure.as_str()));
        assert!(!info.discovered);
        cycle(&worker).await;
        assert_eq!(transport.requests.load(Ordering::SeqCst), 1);
        *transport.failure.lock().unwrap() = None;
        tokio::time::advance(Duration::from_secs(
            if failure == UpstreamInfoFailure::Unauthorized {
                1800
            } else {
                30
            },
        ))
        .await;
        cycle(&worker).await;
        assert_eq!(transport.requests.load(Ordering::SeqCst), 2);
        assert!(
            bundle
                .service()
                .read_quota(&id)
                .await
                .unwrap()
                .unwrap()
                .upstream
                .unwrap()
                .discovered
        );
    }
}

#[tokio::test(start_paused = true)]
async fn known_peer_identity_changes_only_on_definitive_detection() {
    for (response, failure) in [
        (http_failure(401), UpstreamInfoFailure::Unauthorized),
        (http_failure(403), UpstreamInfoFailure::Unauthorized),
        (http_failure(404), UpstreamInfoFailure::Unsupported),
        (http_failure(405), UpstreamInfoFailure::Unsupported),
        (http_failure(501), UpstreamInfoFailure::Unsupported),
        (
            PeerFetchFailure::Http {
                status: 403,
                retry_after: None,
                body: br#"{"error":{"code":"peer_sharing_disabled"}}"#.to_vec(),
            },
            UpstreamInfoFailure::SharingDisabled,
        ),
        (http_failure(503), UpstreamInfoFailure::Unavailable),
        (http_failure(429), UpstreamInfoFailure::RateLimited),
        (
            PeerFetchFailure::ResponseTooLarge,
            UpstreamInfoFailure::InvalidResponse,
        ),
    ] {
        let (bundle, accounts, transport, id) = fixture(None);
        let before = bundle.service().refresh_quota(&id).await.unwrap();
        assert!(!before.windows.is_empty());
        tokio::time::advance(Duration::from_secs(15)).await;
        *transport.failure.lock().unwrap() = Some(response);
        let result = bundle.service().refresh_quota(&id).await;
        let clears_identity = matches!(
            failure,
            UpstreamInfoFailure::Unsupported | UpstreamInfoFailure::SharingDisabled
        );
        assert_eq!(result.is_ok(), clears_identity);
        let clears_data = clears_identity || failure == UpstreamInfoFailure::Unauthorized;
        let quota = bundle.service().read_quota(&id).await.unwrap().unwrap();
        let info = quota.upstream.as_ref().unwrap();
        assert_eq!(info.discovered, !clears_identity);
        assert_eq!(info.last_error.as_deref(), Some(failure.as_str()));
        assert_eq!(quota.windows.is_empty(), clears_data);
        assert_eq!(info.observed_at.is_none(), clears_data);
        assert_eq!(
            bundle
                .service()
                .read_summary(&id)
                .await
                .unwrap()
                .unwrap()
                .upstream,
            quota.upstream
        );
        let account = accounts.accounts.lock().unwrap()[0].clone();
        assert_eq!(
            bundle.scheduling_source().is_peer(&account),
            !clears_identity
        );
        assert_eq!(
            bundle
                .scheduling_source()
                .signal(&account, Some("model"), SystemTime::now())
                .is_none(),
            clears_data
        );

        if failure == UpstreamInfoFailure::Unsupported {
            // 持久化记录用 unavailable 的原因标记不支持互联时，重启后也应按普通 API Key 处理
            accounts.records.lock().unwrap().get_mut(&id).unwrap().quota =
                serde_json::from_value(serde_json::json!({
                    "object": "cpr.peer.unavailable",
                    "schema_version": 1,
                    "connection_revision": info.connection_revision,
                    "reason": "unsupported",
                }))
                .unwrap();
        }
        drop(bundle);
        let restarted = initialize(accounts, transport);
        let restored = restarted.service().read_quota(&id).await.unwrap().unwrap();
        assert!(!restarted.scheduling_source().is_peer(&account));
        assert_eq!(
            restored.upstream.as_ref().unwrap().discovered,
            !clears_identity
        );
        assert_eq!(restored.windows.is_empty(), clears_data);
        if clears_data {
            assert_eq!(
                restored.upstream.as_ref().unwrap().last_error.as_deref(),
                Some(failure.as_str())
            );
        }
        assert_eq!(
            restarted
                .service()
                .read_summary(&id)
                .await
                .unwrap()
                .unwrap()
                .upstream,
            restored.upstream
        );
        assert_eq!(
            restarted.scheduling_source().is_peer(&account),
            !clears_identity
        );
    }
}

#[tokio::test(start_paused = true)]
async fn peer_detection_after_revocation_is_scoped_to_the_connection() {
    for (response, failure) in [
        (http_failure(401), UpstreamInfoFailure::Unauthorized),
        (http_failure(404), UpstreamInfoFailure::Unsupported),
    ] {
        let (bundle, accounts, transport, id) = fixture(None);
        bundle.service().refresh_quota(&id).await.unwrap();
        tokio::time::advance(Duration::from_secs(15)).await;
        *transport.failure.lock().unwrap() = Some(response);
        let _result = bundle.service().refresh_quota(&id).await;
        let initial = accounts.accounts.lock().unwrap()[0].clone();
        let edited = initial.clone().with_notes(Some("保留连接身份".into()));
        *accounts.accounts.lock().unwrap() = vec![edited.clone()];
        bundle.service().account_changed(&id).await.unwrap();
        assert_eq!(
            bundle
                .service()
                .read_summary(&id)
                .await
                .unwrap()
                .unwrap()
                .upstream
                .unwrap()
                .discovered,
            failure == UpstreamInfoFailure::Unauthorized
        );

        // 地址和密钥修改推进凭据版本，出口变化则改变同一版本的连接身份
        for replacement in [
            edited.with_outbound_proxy(Some(
                OutboundProxy::parse("http://other.invalid:8080").unwrap(),
            )),
            ProviderAccount::new(
                id.clone(),
                initial.provider().clone(),
                "替换连接".into(),
                None,
                "peer_test".into(),
                CredentialRevision::new(2).unwrap(),
                None,
            )
            .with_account_facts(
                true,
                CredentialState::Ready,
                QuotaState::unknown(),
                None,
                None,
            ),
        ] {
            *accounts.accounts.lock().unwrap() = vec![replacement];
            bundle.service().account_changed(&id).await.unwrap();
            let detail = bundle.service().read_quota(&id).await.unwrap().unwrap();
            assert!(!detail.upstream.as_ref().unwrap().discovered);
            assert!(detail.upstream.as_ref().unwrap().last_error.is_none());
            assert_eq!(
                bundle
                    .service()
                    .read_summary(&id)
                    .await
                    .unwrap()
                    .unwrap()
                    .upstream,
                detail.upstream
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn manual_rediscovery_does_not_wait_for_authorization_backoff_but_respects_retry_after() {
    for retry_after in [None, Some(Duration::from_secs(90))] {
        let (mut bundle, _, transport, id) = fixture(None);
        bundle.service().refresh_quota(&id).await.unwrap();
        tokio::time::advance(Duration::from_secs(15)).await;
        *transport.failure.lock().unwrap() = Some(PeerFetchFailure::Http {
            status: 401,
            body: Vec::new(),
            retry_after,
        });
        assert!(bundle.service().refresh_quota(&id).await.is_err());
        let worker = worker(&mut bundle);
        *transport.failure.lock().unwrap() = None;
        let delay = retry_after.unwrap_or(Duration::from_secs(15));
        tokio::time::advance(delay - Duration::from_secs(1)).await;
        assert!(bundle.service().refresh_quota(&id).await.is_err());
        assert_eq!(transport.requests.load(Ordering::SeqCst), 2);
        tokio::time::advance(Duration::from_secs(1)).await;
        cycle(&worker).await;
        assert_eq!(transport.requests.load(Ordering::SeqCst), 2);
        let recovered = bundle.service().refresh_quota(&id).await.unwrap();
        assert_eq!(transport.requests.load(Ordering::SeqCst), 3);
        assert!(recovered.upstream.as_ref().unwrap().discovered);
        assert!(recovered.upstream.as_ref().unwrap().last_error.is_none());
        assert!(!recovered.windows.is_empty());
    }
}

fn http_failure(status: u16) -> PeerFetchFailure {
    PeerFetchFailure::Http {
        status,
        retry_after: None,
        body: Vec::new(),
    }
}

fn fixture(
    failure: Option<PeerFetchFailure>,
) -> (
    PeerUpstreamBundle,
    Arc<TestAccounts>,
    Arc<DetectionTransport>,
    ProviderAccountId,
) {
    let record = account("acct_peer", "openai", "peer_test");
    let id = record.id().clone();
    let accounts = Arc::new(TestAccounts {
        accounts: Mutex::new(vec![record]),
        ..Default::default()
    });
    let transport = Arc::new(DetectionTransport {
        requests: AtomicUsize::new(0),
        failure: Mutex::new(failure),
    });
    (
        initialize(accounts.clone(), transport.clone()),
        accounts,
        transport,
        id,
    )
}

fn initialize(
    accounts: Arc<TestAccounts>,
    transport: Arc<DetectionTransport>,
) -> PeerUpstreamBundle {
    let mut provider = UnavailableProvider::new("openai");
    provider.peer_enabled = true;
    let registry =
        ProviderAdminRegistry::new([Arc::new(provider) as Arc<dyn ProviderAdmin>]).unwrap();
    initialize_peer_upstream(accounts, &registry, transport).unwrap()
}

fn worker(bundle: &mut PeerUpstreamBundle) -> WorkerRegistration {
    let WorkerContribution::Registration(worker) = bundle.take_worker_contributions().remove(0)
    else {
        panic!("scheduled worker")
    };
    worker
}

async fn cycle(worker: &WorkerRegistration) {
    let WorkerRunnable::Scheduled { task, .. } = &worker.runnable else {
        panic!("scheduled worker")
    };
    task.run_cycle(WorkerCycleContext::new(
        worker.id.clone(),
        None,
        CancellationToken::new(),
    ))
    .await
    .unwrap();
}

struct DetectionTransport {
    requests: AtomicUsize,
    failure: Mutex<Option<PeerFetchFailure>>,
}

#[async_trait]
impl PeerTransport for DetectionTransport {
    async fn fetch(
        &self,
        _account: &ProviderAccount,
        _connection: &PeerConnection,
    ) -> Result<Vec<u8>, PeerFetchFailure> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        if let Some(failure) = self.failure.lock().unwrap().as_ref() {
            return Err(failure.clone());
        }
        Ok(peer_snapshot(true))
    }
}
