//! 授权回调在交换前核对当前出口，已发出的轮换保留原凭据版本与租约

use super::{AuthorizationService, CredentialService, documents_tests::fixture};
use crate::support::MemoryPorts;
use gateway_admin::{
    model::{
        MutationActor, MutationContext, Revision,
        provider_credentials::{
            AuthorizationMutationTarget, AuthorizationOwnerBinding, CompleteAuthorization,
            PendingAuthorizationMutation, PreparedAuthorizationCredential,
        },
    },
    ports::provider::ProviderAdminErrorKind as Kind,
};
use gateway_core::account::OutboundProxy;
use serde_json::json;
use std::sync::{Arc, atomic::Ordering};
use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::path};

async fn start(
    credentials: CredentialService,
    store: &Arc<MemoryPorts>,
    target: AuthorizationMutationTarget,
    proxy: Option<OutboundProxy>,
) -> (AuthorizationService, CompleteAuthorization) {
    let service = AuthorizationService {
        kind: credentials.kind.clone(),
        oauth: credentials.oauth.clone(),
        credentials: Arc::new(credentials),
        store: store.clone(),
    };
    let context = MutationContext {
        actor: MutationActor::System,
        request_id: "authorization-test".into(),
    };
    let mutation = PendingAuthorizationMutation::new(
        service.kind.clone(),
        target,
        AuthorizationOwnerBinding::from_context(&context),
    )
    .with_outbound_proxy(proxy);
    let started = service.start(mutation).await.unwrap();
    let command = CompleteAuthorization {
        context,
        flow_id: started.flow_id,
        callback_url: "fixture-code".into(),
        settings: None,
    };
    (service, command)
}

async fn mock_exchange(server: &MockServer, on_identity: impl Fn() + Send + Sync + 'static) {
    Mock::given(path("/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token":"fixture-access", "refresh_token":"rotated",
            "token_type":"Bearer", "expires_in":3600, "scope":"fixture-resource"
        })))
        .expect(2)
        .mount(server)
        .await;
    Mock::given(path("/userinfo"))
        .respond_with(move |_: &Request| {
            on_identity();
            ResponseTemplate::new(200).set_body_json(json!({"id":"fixture-subject"}))
        })
        .expect(1)
        .mount(server)
        .await;
}

#[tokio::test]
async fn paused_reauthorization_releases_claim_and_retries_with_current_route() {
    let (server, credentials, store) = fixture().await;
    let original = MockServer::start().await;
    let proxy = OutboundProxy::parse(&original.uri()).unwrap();
    let account = {
        let mut loaded = store.primary().loaded.lock().unwrap();
        loaded.account = loaded
            .account
            .clone()
            .with_outbound_proxy(Some(proxy.clone()));
        loaded.account.clone()
    };
    let (service, command) = start(
        credentials,
        &store,
        AuthorizationMutationTarget::Reauthorize {
            account_id: account.id().clone(),
        },
        Some(proxy),
    )
    .await;
    store.outbound_blocked.store(true, Ordering::SeqCst);
    let error = service.complete(command.clone()).await.unwrap_err();
    assert_eq!(error.kind(), Kind::Conflict);
    assert!(server.received_requests().await.unwrap().is_empty());
    assert!(original.received_requests().await.unwrap().is_empty());
    assert_eq!(store.active_leases(), 0);

    // 改为允许直连后，重试同一授权流程不能回用已停用的代理
    store.primary().loaded.lock().unwrap().account = account.clone().with_outbound_proxy(None);
    store.outbound_blocked.store(false, Ordering::SeqCst);
    let during_exchange = store.clone();
    mock_exchange(&server, move || {
        assert_eq!(during_exchange.active_leases(), 2);
        during_exchange
            .outbound_blocked
            .store(true, Ordering::SeqCst);
    })
    .await;
    let prepared = service.complete(command).await.unwrap();
    let PreparedAuthorizationCredential::Reauthorize(rotation) = &prepared.credential else {
        panic!("expected reauthorization");
    };
    assert_eq!(&rotation.facts().account_id, account.id());
    assert_eq!(
        rotation.facts().expected_credential_revision,
        Revision::new(account.revision().get()).unwrap()
    );
    assert!(original.received_requests().await.unwrap().is_empty());
    assert_eq!(store.active_leases(), 2);
    drop(prepared);
    assert_eq!(store.active_leases(), 0);
}

#[tokio::test]
async fn exchange_failure_releases_rotation_leases_and_claim() {
    let (server, credentials, store) = fixture().await;
    let account_id = store.primary().loaded.lock().unwrap().account.id().clone();
    let (service, command) = start(
        credentials,
        &store,
        AuthorizationMutationTarget::Reauthorize { account_id },
        None,
    )
    .await;
    let during_exchange = store.clone();
    Mock::given(path("/token"))
        .respond_with(move |_: &Request| {
            assert_eq!(during_exchange.active_leases(), 2);
            ResponseTemplate::new(503)
        })
        .expect(1)
        .mount(&server)
        .await;
    let error = service.complete(command.clone()).await.unwrap_err();
    assert_eq!(error.kind(), Kind::Unavailable);
    assert_eq!(store.active_leases(), 0);
    store.outbound_blocked.store(true, Ordering::SeqCst);
    assert_eq!(
        service.complete(command).await.unwrap_err().kind(),
        Kind::Conflict
    );
}

#[tokio::test]
async fn create_keeps_selected_proxy_without_a_rotation_lease() {
    let (server, credentials, store) = fixture().await;
    let proxy_server = MockServer::start().await;
    let proxy = OutboundProxy::parse(&proxy_server.uri()).unwrap();
    let (service, command) = start(
        credentials,
        &store,
        AuthorizationMutationTarget::Create { name: "New".into() },
        Some(proxy.clone()),
    )
    .await;
    mock_exchange(&proxy_server, || {}).await;
    let prepared = service.complete(command).await.unwrap();
    let PreparedAuthorizationCredential::Create(created) = &prepared.credential else {
        panic!("expected new account");
    };
    assert_eq!(created.outbound_proxy.as_ref(), Some(&proxy));
    assert!(server.received_requests().await.unwrap().is_empty());
    assert_eq!(store.active_leases(), 0);
}
