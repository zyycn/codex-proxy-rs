//! Cloudflare Cookie 的并发隔离、作用域、过期与失败恢复

use super::*;
use provider_openai::credential::CodexCredentialLease;
use secrecy::ExposeSecret as _;

fn select(selector: &CodexCredentialSelector, id: &str) -> CodexCredentialLease {
    select_url(
        selector,
        id,
        "https://chatgpt.com/backend-api/codex/responses",
    )
}

fn select_url(selector: &CodexCredentialSelector, id: &str, url: &str) -> CodexCredentialLease {
    let attempt = attempt_with_required(BTreeSet::new(), Some(ProviderAccountId::new(id).unwrap()));
    block_on(selector.select(&SelectCodexCredential {
        protocol: gateway_protocol::openai::OPENAI_PROTOCOL,
        upstream_model: "gpt-5.4",
        request_url: &Url::parse(url).unwrap(),
        attempt: &attempt,
        session_affinity_key: None,
    }))
    .unwrap()
}

fn capture(
    selector: &CodexCredentialSelector,
    lease: &CodexCredentialLease,
    headers: &[&str],
) -> Option<u64> {
    block_on(selector.capture_response_cookies(
        lease.account(),
        lease.cloudflare_cookies(),
        &Url::parse("https://chatgpt.com/backend-api/codex/alpha/search").unwrap(),
        &headers.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
    ))
    .unwrap()
    .credential_revision
}

#[test]
fn concurrent_responses_merge_disjoint_updates_and_protect_newer_values() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_primary", "test-a");
    create_account(&store, "acct_other", "test-b");
    let cache = Arc::new(MemorySessionAffinity::default());
    let selector = selector_with_affinity(
        &store,
        Arc::new(TestLeaseCoordinator::default()),
        cache.clone(),
    );
    let a = select(&selector, "acct_primary");
    let b = select(&selector, "acct_primary");
    let c = select(&selector, "acct_primary");
    assert_eq!(
        capture(
            &selector,
            &a,
            &["__cf_bm=current; Path=/; Secure; Max-Age=300"]
        ),
        None
    );
    assert_eq!(
        capture(
            &selector,
            &b,
            &[
                "__cf_bm=late; Path=/; Secure",
                "_cfuvid=other; Path=/; Secure"
            ]
        ),
        None
    );
    assert_eq!(
        capture(
            &selector,
            &c,
            &[
                "__cf_bm=; Path=/; Max-Age=0",
                "cf_clearance=scoped; Path=/not-sent"
            ]
        ),
        None
    );
    let next = select(&selector, "acct_primary");
    assert_eq!(next.cookies().len(), 2);
    assert_eq!(next.cookies()[0].value.expose_secret(), "current");
    assert_eq!(next.cookies()[1].name, "_cfuvid");
    assert!(select(&selector, "acct_other").cookies().is_empty());
    assert_eq!(a.account().revision(), next.account().revision());
    assert!(
        block_on(store.repository().load_complete_data(next.account()))
            .unwrap()
            .cookies()
            .is_empty()
    );
    assert_eq!(
        capture(&selector, &next, &["__cf_bm=; Path=/; Max-Age=0"]),
        None
    );
    assert_eq!(select(&selector, "acct_primary").cookies().len(), 1);
    cache.expire_resources();
    assert!(select(&selector, "acct_primary").cookies().is_empty());
}

#[test]
fn challenge_shortens_only_cache_lifetime_and_block_clears_only_sent_entries() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_primary", "test-a");
    let cache = Arc::new(MemorySessionAffinity::default());
    let selector = selector_with_affinity(
        &store,
        Arc::new(TestLeaseCoordinator::default()),
        cache.clone(),
    );
    let first = select(&selector, "acct_primary");
    let revision = capture(
        &selector,
        &first,
        &[
            "cf_clearance=old; Path=/; Domain=chatgpt.com; Secure; Max-Age=3600",
            "oai-did=stable; Path=/; Secure",
        ],
    )
    .unwrap();
    let sent = select(&selector, "acct_primary");
    assert_eq!(sent.cookies().len(), 2);
    assert_eq!(
        capture(&selector, &sent, &["oai-did=stable; Path=/; Secure"]),
        None
    );
    assert!(cache.resource_ttls()[0] > Duration::from_secs(3500));
    block_on(selector.record_failure(
        sent.account(),
        sent.authentication(),
        sent.cloudflare_cookies(),
        CodexAccountFailure::CloudflareChallenge { retry_after: None },
        None,
    ))
    .unwrap();
    let ttl = cache.resource_ttls()[0];
    assert!(ttl > Duration::ZERO && ttl <= Duration::from_secs(120));
    block_on(selector.record_failure(
        sent.account(),
        sent.authentication(),
        sent.cloudflare_cookies(),
        CodexAccountFailure::CloudflarePathBlocked,
        None,
    ))
    .unwrap();
    assert_eq!(cache.resource_ttls(), [ttl]);
    let current = select(&selector, "acct_primary");
    block_on(selector.record_failure(
        current.account(),
        current.authentication(),
        current.cloudflare_cookies(),
        CodexAccountFailure::CloudflarePathBlocked,
        None,
    ))
    .unwrap();
    assert!(cache.resource_ttls().is_empty());
    let account = store.account("acct_primary").unwrap();
    assert_eq!(account.revision().get(), revision);
    let data = block_on(store.repository().load_complete_data(&account)).unwrap();
    assert_eq!(data.cookies().len(), 1);
    assert_eq!(data.cookies()[0].name, "oai-did");
    assert_eq!(data.cookies()[0].expires_at, None);
}

#[test]
fn recovery_preserves_cookies_outside_the_failed_requests_path() {
    let store = Arc::new(MemoryAccountStore::default());
    let id = "acct_primary";
    create_account(&store, id, "test-a");
    let selector = selector(&store, Arc::new(TestLeaseCoordinator::default()));
    let search = || {
        select_url(
            &selector,
            id,
            "https://chatgpt.com/backend-api/codex/alpha/search",
        )
    };
    capture(
        &selector,
        &search(),
        &[
            "__cf_bm=common; Path=/; Secure; Max-Age=3600",
            "__cf_bm=search; Path=/backend-api/codex/alpha; Secure; Max-Age=3600",
        ],
    );
    let before = search();
    assert_eq!(before.cookies().len(), 2);
    let expires = before
        .cookies()
        .iter()
        .find(|c| c.path == "/backend-api/codex/alpha")
        .unwrap()
        .expires_at;
    for failure in [
        CodexAccountFailure::CloudflareChallenge { retry_after: None },
        CodexAccountFailure::CloudflarePathBlocked,
    ] {
        let sent = select(&selector, id);
        assert_eq!(sent.cookies().len(), 1);
        block_on(selector.record_failure(
            sent.account(),
            sent.authentication(),
            sent.cloudflare_cookies(),
            failure,
            None,
        ))
        .unwrap();
        let next = search();
        let scoped = next
            .cookies()
            .iter()
            .find(|c| c.path == "/backend-api/codex/alpha")
            .unwrap();
        assert_eq!(scoped.expires_at, expires);
        assert_eq!(scoped.value.expose_secret(), "search");
    }
    assert!(select(&selector, id).cookies().is_empty());
}

#[tokio::test(start_paused = true)]
async fn slow_cookie_cache_does_not_block_oauth_or_redirect_cloudflare_writes_to_credentials() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_primary", "test-a");
    let cache = Arc::new(MemorySessionAffinity::with_operation_delay(
        Duration::from_secs(5),
    ));
    let selector = selector_with_affinity(
        &store,
        Arc::new(TestLeaseCoordinator::default()),
        cache.clone(),
    );
    let attempt = attempt_with_required(
        BTreeSet::new(),
        Some(ProviderAccountId::new("acct_primary").unwrap()),
    );
    let origin = Url::parse("https://chatgpt.com/backend-api/codex/alpha/search").unwrap();
    let started = tokio::time::Instant::now();
    let lease = selector
        .select(&SelectCodexCredential {
            protocol: gateway_protocol::openai::OPENAI_PROTOCOL,
            upstream_model: "gpt-5.4",
            request_url: &origin,
            attempt: &attempt,
            session_affinity_key: None,
        })
        .await
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(lease.cloudflare_cookies().is_none());
    let outcome = selector
        .capture_response_cookies(
            lease.account(),
            lease.cloudflare_cookies(),
            &origin,
            &[
                "__cf_bm=transient; Path=/; Secure".to_owned(),
                "__Secure-authjs.session-token=login; Path=/; Secure".to_owned(),
            ],
        )
        .await
        .unwrap();
    assert!(outcome.credential_revision.is_some());
    assert!(cache.resource_ttls().is_empty());
    let account = store.account("acct_primary").unwrap();
    let data = store
        .repository()
        .load_complete_data(&account)
        .await
        .unwrap();
    assert_eq!(data.cookies().len(), 1);
    assert_eq!(data.cookies()[0].name, "__Secure-authjs.session-token");
}
