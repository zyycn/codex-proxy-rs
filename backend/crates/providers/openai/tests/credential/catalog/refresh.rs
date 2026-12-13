//! 对应生产职责的行为测试

use super::*;
use gateway_protocol::openai::OPENAI_PROTOCOL;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

#[tokio::test]
async fn invalidation_queues_background_refresh_without_an_upstream_etag() {
    let store = Arc::new(MemoryAccountStore::default());
    let service = service(&store);
    service
        .invalidate_accounts(&[ProviderAccountId::new("acct_first").unwrap()])
        .await
        .unwrap();
    service
        .invalidate_accounts(&[ProviderAccountId::new("acct_first").unwrap()])
        .await
        .unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        service.wait_for_refresh(),
    )
    .await
    .expect("configuration invalidation must wake the catalog worker");
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(50),
            service.wait_for_refresh(),
        )
        .await
        .is_err(),
        "duplicate invalidations should share one pending refresh"
    );
}

#[tokio::test]
async fn matching_etag_renews_only_its_account_until_the_next_change_or_expiry() {
    use gateway_core::account::AccountCatalogObservation;
    use std::time::{Duration, SystemTime};

    let store = Arc::new(MemoryAccountStore::default());
    let active = seed_account(&store, "acct_active").await;
    let idle = seed_account(&store, "acct_idle").await;
    let document = [&[0_u8][..], OFFICIAL_FIXTURE].concat();
    let old_tag = r#""v1""#;
    let new_tag = r#""v2""#;
    let observed_at = SystemTime::now() - Duration::from_mins(61);
    for account in [&active, &idle] {
        assert!(
            store
                .save_account_catalog(
                    &AccountCatalogObservation {
                        account_id: account.id().clone(),
                        revision: account.revision(),
                        plan: account.plan_type().map(str::to_owned),
                        observed_at,
                        etag: Some(old_tag.to_owned()),
                    },
                    &document
                )
                .await
                .unwrap()
        );
    }
    let server = MockServer::start().await;
    for account in [&active, &idle] {
        Mock::given(method("GET"))
            .and(path("/codex/models"))
            .and(header(
                "chatgpt-account-id",
                format!("chatgpt-{}", account.id()),
            ))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("etag", old_tag)
                    .set_body_raw(OFFICIAL_FIXTURE, "application/json"),
            )
            .expect(1)
            .mount(&server)
            .await;
    }
    let service = service_with_catalog_cache(&store, server.uri(), catalog_cache());
    service.restore().await.unwrap();
    assert!(!service.observe_response_etag(&active, old_tag).unwrap());
    service.refresh_catalogs().await.unwrap();
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].headers["chatgpt-account-id"],
        "chatgpt-acct_idle"
    );

    tokio::time::pause();
    tokio::time::advance(Duration::from_mins(59)).await;
    service.refresh_catalogs().await.unwrap();
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    tokio::time::advance(Duration::from_mins(1)).await;
    tokio::time::resume();
    service.refresh_catalogs().await.unwrap();
    server.verify().await;

    server.reset().await;
    Mock::given(method("GET"))
        .and(path("/codex/models"))
        .and(header("chatgpt-account-id", "chatgpt-acct_active"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("etag", new_tag)
                .set_body_json(
                    serde_json::json!({"models":[{"slug":"active-only","display_name":"Active"}]}),
                ),
        )
        .expect(1)
        .mount(&server)
        .await;
    assert!(!service.observe_response_etag(&active, old_tag).unwrap());
    assert!(
        service
            .observe_response_etag(&active, "change-hint")
            .unwrap()
    );
    assert!(!service.observe_response_etag(&active, old_tag).unwrap());
    service.refresh_catalogs().await.unwrap();
    assert!(
        !service
            .observe_response_etag(&active, "change-hint")
            .unwrap()
    );
    assert!(!service.observe_response_etag(&active, new_tag).unwrap());
    service.refresh_catalogs().await.unwrap();
    assert_eq!(
        service.cached_account_models(&active).unwrap().unwrap(),
        ["active-only"]
    );
    server.verify().await;
}

#[tokio::test]
async fn simultaneous_periodic_refreshes_share_the_completed_scan() {
    let store = Arc::new(MemoryAccountStore::default());
    for index in 0..64 {
        seed_account(&store, &format!("acct_refresh_{index:02}")).await;
    }
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/codex/models"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(OFFICIAL_FIXTURE.to_vec(), "application/json")
                .set_delay(std::time::Duration::from_millis(20)),
        )
        .expect(64)
        .mount(&server)
        .await;
    let service = service_with_catalog_cache(&store, server.uri(), catalog_cache());
    tokio::try_join!(
        service.refresh_catalogs(),
        service.refresh_catalogs(),
        service.refresh_catalogs(),
    )
    .unwrap();
    server.verify().await;
}

#[tokio::test]
async fn api_key_background_catalog_preserves_negotiated_reasoning_levels_and_entitlements() {
    use gateway_core::routing::ProviderModelContent;
    use provider_openai::credential::ResponsesTransport;
    use provider_openai::transport::CodexCatalogCapabilityEvidence;
    use serde_json::json;

    let upstream = MockServer::start().await;
    let store = Arc::new(MemoryAccountStore::default());
    store
        .seed_api_key("acct_api", upstream.uri(), ResponsesTransport::Http)
        .await;
    let original = json!({"slug":"z-unknown-reasoning", "display_name":"Unknown reasoning"});
    let second = json!({
        "slug":"vendor/model", "display_name":"Second upstream model",
        "default_reasoning_level":"high",
        "supported_reasoning_levels":[{"effort":"high","description":"Upstream description"}]
    });
    Mock::given(method("GET"))
        .and(path("/models"))
        .respond_with({
            let native = json!({"models":[original, second]});
            move |request: &Request| {
                if request.url.query() == Some("client_version=0.144.0") {
                    ResponseTemplate::new(200).set_body_json(&native)
                } else {
                    ResponseTemplate::new(200).set_body_json(json!({"data":[
                        {"id":"z-unknown-reasoning"}, {"id":"vendor/model"}
                    ]}))
                }
            }
        })
        .expect(1)
        .mount(&upstream)
        .await;
    let service = service_with_catalog_cache(&store, upstream.uri(), catalog_cache());
    service
        .refresh_catalogs()
        .await
        .expect("native background directory");
    let snapshot = service.cached().unwrap().unwrap();
    assert_eq!(
        snapshot.models()[0].capabilities().reasoning(),
        CodexCatalogCapabilityEvidence::Unknown
    );
    let account = store.account("acct_api").unwrap();
    assert_eq!(
        service.cached_account_models(&account).unwrap().unwrap(),
        ["z-unknown-reasoning", "vendor/model"]
    );
    let models = service
        .client_model_catalog(&client_scope(&[account]), OPENAI_PROTOCOL, false)
        .await
        .unwrap();
    assert_eq!(
        models
            .iter()
            .map(|model| model.model.as_str())
            .collect::<Vec<_>>(),
        ["z-unknown-reasoning", "vendor/model"]
    );
    for (model, expected) in models.iter().zip([original, second]) {
        let ProviderModelContent::Native(payload) = &model.content else {
            panic!("native model expected")
        };
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(payload.body()).unwrap(),
            expected
        );
    }
    upstream.verify().await;
}

#[tokio::test]
async fn failed_catalog_write_keeps_the_snapshot_and_retries_without_account_backoff() {
    let store = Arc::new(MemoryAccountStore::default());
    let account = seed_account(&store, "acct_write").await;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/codex/models"))
        .respond_with(SequencedCatalogResponder {
            calls: Arc::new(AtomicUsize::new(0)),
            bodies: [
                br#"{"models":[{"slug":"before","display_name":"Before"}]}"#,
                br#"{"models":[{"slug":"after","display_name":"After"}]}"#,
            ],
        })
        .expect(3)
        .mount(&server)
        .await;
    let service = service_with_catalog_cache(&store, server.uri(), catalog_cache());
    service.refresh_catalogs().await.unwrap();
    service.observe_response_etag(&account, "updated").unwrap();
    store.fail_catalog_write.store(true, Ordering::SeqCst);
    assert!(matches!(
        service.refresh_catalogs().await,
        Err(CodexCredentialCatalogError::Store(_))
    ));
    assert_eq!(
        service.cached_account_models(&account).unwrap().unwrap(),
        ["before"]
    );
    store.fail_catalog_write.store(false, Ordering::SeqCst);
    service.refresh_catalogs().await.unwrap();
    assert_eq!(
        service.cached_account_models(&account).unwrap().unwrap(),
        ["after"]
    );
    server.verify().await;
}

#[tokio::test]
async fn manual_catalog_recovery_releases_backoff_and_keeps_a_newer_etag() {
    let store = Arc::new(MemoryAccountStore::default());
    let account = seed_account(&store, "acct_manual").await;
    let healthy = seed_account(&store, "acct_healthy").await;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/codex/models"))
        .and(header("chatgpt-account-id", "chatgpt-acct_manual"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .with_priority(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/codex/models"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("etag", r#""v1""#)
                .set_body_raw(OFFICIAL_FIXTURE, "application/json"),
        )
        .expect(4)
        .mount(&server)
        .await;
    let service = service_with_catalog_cache(&store, server.uri(), catalog_cache());
    service.refresh_catalogs().await.unwrap();
    assert!(service.observe_response_etag(&account, "v2").unwrap());
    assert!(
        service
            .observe_response_etag(&healthy, "healthy-change")
            .unwrap()
    );
    service.wait_for_refresh().await;
    service.refresh_catalogs().await.unwrap();
    assert_eq!(server.received_requests().await.unwrap().len(), 3);
    assert!(service.cached_account_models(&account).unwrap().is_none());
    service.refresh_account_catalog(account.id()).await.unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        service.wait_for_refresh(),
    )
    .await
    .unwrap();
    service.refresh_catalogs().await.unwrap();
    assert!(!service.observe_response_etag(&account, "v2").unwrap());
    server.verify().await;
}

#[tokio::test]
async fn periodic_failure_arms_an_idle_catalog_worker_without_an_etag() {
    use std::time::Duration;
    let store = Arc::new(MemoryAccountStore::default());
    let account = seed_account(&store, "acct_periodic").await;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/codex/models"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .with_priority(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/codex/models"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(OFFICIAL_FIXTURE, "application/json"))
        .expect(1)
        .mount(&server)
        .await;
    let service = service_with_catalog_cache(&store, server.uri(), catalog_cache());
    let wake = service.wait_for_refresh();
    tokio::pin!(wake);
    tokio::select! {
        biased;
        () = &mut wake => panic!("idle worker woke without a due account"),
        result = service.refresh_catalogs() => result.unwrap(),
    }
    tokio::time::pause();
    assert!(
        tokio::time::timeout(Duration::from_secs(59), &mut wake)
            .await
            .is_err()
    );
    tokio::time::timeout(Duration::from_secs(2), wake)
        .await
        .expect("periodic failure must arm the retry");
    tokio::time::resume();
    service.refresh_catalogs().await.unwrap();
    assert!(service.cached_account_models(&account).unwrap().is_some());
    server.verify().await;
}

async fn accept_catalog_request(listener: &TcpListener) -> TcpStream {
    let (socket, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
        .await
        .expect("expected an upstream catalog request")
        .unwrap();
    let mut reader = BufReader::new(socket);
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    assert!(line.starts_with("GET /codex/models?"));
    loop {
        line.clear();
        assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            return reader.into_inner();
        }
    }
}

const PARTIAL_CATALOG: &[u8] = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{";

async fn stalled_catalog<T>(
    listener: &TcpListener,
    request: impl Future<Output = T>,
    partial_body: bool,
) -> (T, u64) {
    tokio::pin!(request);
    let mut socket = tokio::select! {
        _ = &mut request => panic!("catalog request ended before reaching the upstream"),
        socket = accept_catalog_request(listener) => socket,
    };
    if partial_body {
        socket.write_all(PARTIAL_CATALOG).await.unwrap();
    }
    tokio::time::pause();
    let start = tokio::time::Instant::now();
    let result = tokio::time::timeout(Duration::from_secs(35), request)
        .await
        .expect("stalled catalog request must release the connection");
    let elapsed = start.elapsed().as_secs();
    tokio::time::resume();
    (result, elapsed)
}

async fn send_slow_catalog(listener: &TcpListener) {
    let mut socket = accept_catalog_request(listener).await;
    socket.write_all(PARTIAL_CATALOG).await.unwrap();
    for chunk in [
        br#""models":"#.as_slice(),
        b"[",
        br#"{"slug":"#,
        br#""slow","#,
        br#""display_name":"#,
        br#""Slow"}"#,
        b"]}",
    ] {
        tokio::time::pause();
        tokio::time::sleep(Duration::from_secs(20)).await;
        tokio::time::resume();
        socket.write_all(chunk).await.unwrap();
    }
}

#[tokio::test]
async fn discovery_times_out_but_a_due_retry_can_publish_a_slow_catalog() {
    let store = Arc::new(MemoryAccountStore::default());
    let account = seed_account(&store, "acct_slow_retry").await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let service = service_with_catalog_cache(&store, url, catalog_cache());

    let (scan, elapsed) = stalled_catalog(&listener, service.refresh_catalogs(), true).await;
    scan.unwrap();
    assert!((14..=15).contains(&elapsed));
    assert!(service.cached_account_models(&account).unwrap().is_none());
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(61)).await;
    tokio::time::resume();
    let (retry, ()) = tokio::join!(service.refresh_catalogs(), send_slow_catalog(&listener));
    retry.unwrap();
    assert_eq!(
        service.cached_account_models(&account).unwrap().unwrap(),
        ["slow"]
    );
}

#[tokio::test]
async fn manual_refresh_tracks_body_progress_and_keeps_the_catalog_on_stall() {
    let store = Arc::new(MemoryAccountStore::default());
    let account = seed_account(&store, "acct_slow_manual").await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let service = service_with_catalog_cache(&store, url, catalog_cache());
    let (miss, elapsed) = stalled_catalog(
        &listener,
        service.cached_or_refresh_account_catalog(&account),
        true,
    )
    .await;
    assert!(matches!(
        miss,
        Err(CodexCredentialCatalogError::Upstream { .. })
    ));
    assert!((14..=15).contains(&elapsed));

    let (refresh, ()) = tokio::join!(
        service.refresh_account_catalog(account.id()),
        send_slow_catalog(&listener)
    );
    assert_eq!(refresh.unwrap().models(), ["slow"]);
    for partial_body in [false, true] {
        let (refresh, elapsed) = stalled_catalog(
            &listener,
            service.refresh_account_catalog(account.id()),
            partial_body,
        )
        .await;
        assert!(matches!(
            refresh,
            Err(CodexCredentialCatalogError::Upstream { .. })
        ));
        assert!((29..=30).contains(&elapsed));
        assert_eq!(
            service.cached_account_models(&account).unwrap().unwrap(),
            ["slow"]
        );
    }
}
