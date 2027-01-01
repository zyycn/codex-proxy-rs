//! 验证凭据提交后的互联首查、原生额度分派与异步失败边界

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use gateway_admin::{
    model::provider_credentials::{ImportCredentials, ProviderQuota, ProviderQuotaReadRequest},
    ports::{
        peer::PeerUpstreamService,
        provider::{ProviderAdminError, ProviderAdminErrorKind},
    },
};
use gateway_core::{
    account::{ProviderAccount, ProviderAccountId, UpstreamInfoSource, UpstreamSchedulingSignal},
    error::StoreError,
    routing::ProviderKind,
};

use super::super::{
    AdminHarness,
    accounts::{
        FakeAccountStore, FakeProviderAdmin, account_record, context, document, events,
        paused_account,
    },
};

#[tokio::test]
async fn imported_peer_accounts_should_start_observation_without_waiting_for_network() {
    let events = events();
    let provider = FakeProviderAdmin::new("openai", events.clone());
    provider.set_import_accounts(&[
        ("acct_disabled", "api_key"),
        ("acct_first", "api_key"),
        ("acct_second", "api_key"),
    ]);
    let mut disabled = account_record("openai");
    disabled.id = "acct_disabled".into();
    disabled.authentication_kind = "api_key".into();
    disabled.enabled = false;
    let store = FakeAccountStore::with_account(disabled, events);
    let peer = Arc::new(PendingPeer::default());
    let services = AdminHarness::new()
        .provider(provider.clone())
        .accounts(store)
        .upstream_info(peer.clone())
        .build()
        .await;

    let result = tokio::time::timeout(
        Duration::from_secs(1),
        services
            .credentials()
            .for_provider(&ProviderKind::new("openai").unwrap())
            .unwrap()
            .import_document(ImportCredentials {
                outbound_proxy_id: None,
                settings: None,
                context: context("import-peer"),
                document: document(),
            }),
    )
    .await
    .expect("import must not wait for peer response")
    .expect("import committed");
    peer.wait_for_requests(1).await;
    assert_eq!(peer.changed.lock().unwrap().len(), 3);
    assert_eq!(result.credential_ids.len(), 3);
    assert!(provider.quota_requests().is_empty());
    peer.gate.add_permits(2);
    peer.wait_for_requests(2).await;
    assert_eq!(
        *peer.requests.lock().unwrap(),
        ["acct_first", "acct_second"]
    );
    assert!(provider.quota_requests().is_empty());
}

#[tokio::test]
async fn native_import_observes_only_capable_accounts_owned_by_the_provider() {
    for (kind, has_peer_service) in [
        ("xai", true),
        ("xai", false),
        ("antigravity", true),
        ("antigravity", false),
        ("openai", true),
        ("openai", false),
    ] {
        let events = events();
        let provider = FakeProviderAdmin::new(kind, events.clone());
        provider.set_import_accounts(&[
            ("acct_api_key", "api_key"),
            ("acct_other_provider", "oauth"),
            ("acct_paused", "oauth"),
            ("acct_oauth", "oauth"),
        ]);
        let mut other = account_record("other");
        other.id = "acct_other_provider".into();
        let mut oauth = account_record(kind);
        oauth.id = "acct_oauth".into();
        oauth.enabled = false;
        let store = FakeAccountStore::new(kind, events);
        let mut paused = paused_account(kind);
        paused.id = "acct_paused".into();
        store.set_accounts(vec![other, oauth, paused]);
        let peer = Arc::new(PendingPeer::default());
        peer.gate.add_permits(1);
        let mut harness = AdminHarness::new()
            .provider(provider.clone())
            .accounts(store);
        if has_peer_service {
            harness = harness.upstream_info(peer.clone());
        }
        let services = harness.build().await;
        services
            .credentials()
            .for_provider(&ProviderKind::new(kind).unwrap())
            .unwrap()
            .import_document(ImportCredentials {
                outbound_proxy_id: None,
                settings: None,
                context: context("import-native"),
                document: document(),
            })
            .await
            .expect("native import");
        provider.wait_for_quota_requests(1).await;
        let requests = provider.quota_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].account_id.as_str(), "acct_oauth");
        let peer_requests = peer.requests.lock().unwrap();
        if kind == "openai" && has_peer_service {
            assert_eq!(*peer_requests, ["acct_api_key"]);
        } else {
            assert!(peer_requests.is_empty());
        }
    }
}

struct PendingPeer {
    changed: Mutex<Vec<String>>,
    requests: Mutex<Vec<String>>,
    started: tokio::sync::Notify,
    gate: tokio::sync::Semaphore,
}

impl Default for PendingPeer {
    fn default() -> Self {
        Self {
            changed: Mutex::default(),
            requests: Mutex::default(),
            started: tokio::sync::Notify::new(),
            gate: tokio::sync::Semaphore::new(0),
        }
    }
}

impl PendingPeer {
    async fn wait_for_requests(&self, count: usize) {
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let notified = self.started.notified();
                if self.requests.lock().unwrap().len() >= count {
                    return;
                }
                notified.await;
            }
        })
        .await
        .expect("initial peer observation started");
    }
}

impl UpstreamInfoSource for PendingPeer {
    fn is_peer(&self, _: &ProviderAccount) -> bool {
        false
    }

    fn signal(
        &self,
        _: &ProviderAccount,
        _: Option<&str>,
        _: std::time::SystemTime,
    ) -> Option<UpstreamSchedulingSignal> {
        None
    }
}

#[async_trait]
impl PeerUpstreamService for PendingPeer {
    fn observed_concurrency_limit(
        &self,
        _: &gateway_core::account::QuotaObservationVersion,
        _: std::time::SystemTime,
    ) -> Option<gateway_core::account::AccountConcurrencyLimit> {
        None
    }

    async fn account_changed(&self, id: &ProviderAccountId) -> Result<(), StoreError> {
        self.changed.lock().unwrap().push(id.as_str().into());
        Ok(())
    }
    fn forget(&self, _: &ProviderAccountId) {}
    async fn refresh_quota(
        &self,
        id: &ProviderAccountId,
    ) -> Result<ProviderQuota, ProviderAdminError> {
        self.requests.lock().unwrap().push(id.as_str().into());
        self.started.notify_one();
        self.gate.acquire().await.unwrap().forget();
        Err(ProviderAdminError::new(ProviderAdminErrorKind::Unavailable))
    }
    async fn read_quota(&self, _: &ProviderAccountId) -> Result<Option<ProviderQuota>, StoreError> {
        panic!("unexpected cached read")
    }
    async fn read_summary(
        &self,
        _: &ProviderAccountId,
    ) -> Result<Option<ProviderQuota>, StoreError> {
        panic!("unexpected summary read")
    }
    async fn read_quotas(
        &self,
        _: &[ProviderQuotaReadRequest<'_>],
    ) -> Vec<Result<ProviderQuota, ProviderAdminError>> {
        panic!("unexpected batch read")
    }
}
