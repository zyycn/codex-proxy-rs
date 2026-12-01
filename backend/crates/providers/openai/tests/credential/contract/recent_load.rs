//! 验证近期模型请求量参与新会话选号且不打断可用绑定

use std::time::Instant;

use super::*;

#[tokio::test]
async fn smart_new_sessions_prefer_recently_idle_accounts_and_keep_existing_bindings() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_first", "test-first");
    create_account(&store, "acct_second", "test-second");
    let provider = ProviderKind::new("openai").unwrap();
    let first = ProviderAccountId::new("acct_first").unwrap();
    let feedback = Arc::new(AccountFeedbackStats::default());
    let now = Instant::now();
    for _ in 0..20 {
        feedback.record_request_at(&provider, &first, "gpt-5.4", now, now);
    }
    let affinity = Arc::new(MemorySessionAffinity::default());
    let key = ProviderSessionAffinityKey::try_new("recent-load-bound").unwrap();
    affinity
        .bind(&provider, &key, &first, Duration::from_secs(60))
        .await
        .unwrap();
    let selector = selector_with_runtime(
        &store,
        Arc::new(TestLeaseCoordinator::default()),
        affinity,
        feedback,
        Arc::new(MemoryCooldownPort::new()),
    );
    let request_url = Url::parse(OFFICIAL_CODEX_BASE_URL).unwrap();
    let request_attempt = attempt(BTreeSet::new());
    for (session_affinity_key, expected) in [(None, "acct_second"), (Some(&key), "acct_first")] {
        let selected = selector
            .select(&SelectCodexCredential {
                protocol: gateway_protocol::openai::OPENAI_PROTOCOL,
                upstream_model: "gpt-5.4",
                request_url: &request_url,
                attempt: &request_attempt,
                session_affinity_key,
            })
            .await
            .unwrap();
        assert_eq!(selected.account_id().as_str(), expected);
    }
}
