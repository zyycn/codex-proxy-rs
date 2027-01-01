//! OAuth 续期保留资源服务拒绝，旧凭据反馈不能污染新授权

use super::documents_tests::fixture;
use gateway_core::account::{
    AccountErrorReason, CredentialState, LoadedCredential, PlaintextCredential,
};
use serde_json::json;
use std::{sync::Arc, time::Duration};
use wiremock::{Mock, ResponseTemplate, matchers::path};

fn attach_registration(
    store: &crate::support::MemoryPorts,
    registration: &str,
) -> LoadedCredential {
    let mut loaded = store.primary().loaded.lock().unwrap();
    let mut material = loaded.credential.expose_to_provider().clone();
    material.insert("registration".into(), json!(registration));
    loaded.credential = PlaintextCredential::new(material);
    loaded.clone()
}

#[tokio::test]
async fn denied_refresh_releases_leases_without_advancing_credential_revision() {
    let (server, credentials, store) = fixture().await;
    let loaded = attach_registration(&store, &credentials.oauth.registration());
    *store.blocked_account.lock().unwrap() = Some(loaded.account.id().clone());

    let error = credentials.refresh_current(&loaded).await.unwrap_err();
    assert_eq!(
        error.kind(),
        gateway_admin::ports::provider::ProviderAdminErrorKind::Conflict
    );
    assert!(server.received_requests().await.unwrap().is_empty());
    assert_eq!(store.active_leases(), 0);
    assert_eq!(
        store.primary().loaded.lock().unwrap().account.revision(),
        loaded.account.revision()
    );
}

#[tokio::test]
async fn cancelling_the_request_during_exchange_still_commits_the_rotated_token() {
    let (server, credentials, store) = fixture().await;
    let credentials = Arc::new(credentials);
    let loaded = attach_registration(&store, &credentials.oauth.registration());
    Mock::given(path("/token"))
        .respond_with(
            ResponseTemplate::new(200).set_delay(Duration::from_millis(150)).set_body_json(json!({
                "access_token":"renewed","refresh_token":"rotated","token_type":"Bearer","expires_in":3600
            })),
        )
        .expect(1)
        .mount(&server)
        .await;
    let request = tokio::spawn(async move {
        credentials
            .recover_unauthorized(&loaded.account, "fixture-access")
            .await
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        while server.received_requests().await.unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
        while store.active_leases() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let current = store.primary().loaded.lock().unwrap();
    assert_eq!(
        current.credential.expose_to_provider()["refresh_token"],
        "rotated"
    );
}

#[tokio::test]
async fn token_refresh_preserves_a_denial_recorded_while_refresh_was_in_flight() {
    let (server, credentials, store) = fixture().await;
    let registration = credentials.oauth.registration();
    let loaded = attach_registration(&store, &registration);
    Mock::given(path("/token")).respond_with(ResponseTemplate::new(200).set_body_json(json!({
        "access_token":"fresh-access","token_type":"Bearer","expires_in":3600,"scope":"email fixture-resource"
    }))).expect(2).mount(&server).await;
    {
        let mut current = store.primary().loaded.lock().unwrap();
        current.account = current.account.clone().with_account_facts(
            true,
            CredentialState::Invalid,
            current.account.quota(),
            Some(AccountErrorReason::AccountUnverified),
            Some("需验证".into()),
        );
    }
    let original_catalog = {
        let mut catalog = store.primary().catalog.lock().unwrap();
        let (observation, body) = catalog.as_mut().unwrap();
        observation.etag = Some(registration.clone());
        (observation.observed_at, body.clone())
    };
    let prepared = credentials.refresh_current(&loaded).await.unwrap();
    assert_eq!(
        prepared.facts().preserve_catalog_etag.as_ref(),
        Some(&registration)
    );
    assert!(prepared.facts().preserve_credential_state);
    drop(prepared);
    let revision = credentials.refresh_due(&loaded).await.unwrap();
    {
        let catalog = store.primary().catalog.lock().unwrap();
        let (observation, body) = catalog.as_ref().unwrap();
        assert_eq!(observation.revision, revision);
        assert_eq!(
            (observation.observed_at, body),
            (original_catalog.0, &original_catalog.1)
        );
    }
    let stale = gateway_core::error::ProviderError::new(
        gateway_core::error::ProviderErrorKind::PermissionDenied,
        gateway_core::upstream::UpstreamSendState::Sent,
    )
    .with_status(403)
    .with_upstream_code(gateway_core::error::OpaqueUpstreamValue::new(
        "TOS_VIOLATION",
    ));
    super::record_account_failure(store.as_ref(), &loaded.account, &stale).await;
    let current = store.primary().loaded.lock().unwrap();
    assert_eq!(current.account.revision(), revision);
    assert_eq!(current.account.credential_state(), CredentialState::Invalid);
    assert_eq!(
        current.account.last_error_reason(),
        Some(AccountErrorReason::AccountUnverified)
    );
    assert_eq!(
        current.credential.expose_to_provider()["access_token"],
        "fresh-access"
    );
}

#[tokio::test]
async fn missing_catalog_after_token_renewal_is_repaired_only_by_the_scheduled_catalog_worker() {
    use gateway_core::{
        lifecycle::CancellationToken,
        task::{WorkerContribution, WorkerCycleContext, WorkerKind, WorkerRunnable},
    };
    use std::sync::{Arc, atomic::Ordering};
    let (server, credentials, store) = fixture().await;
    let credentials = Arc::new(credentials);
    let registration = credentials.oauth.registration();
    attach_registration(&store, &registration);
    *store.primary().catalog.lock().unwrap() = None;
    Mock::given(path("/token")).respond_with(ResponseTemplate::new(200).set_body_json(json!({
        "access_token":"fresh-access","token_type":"Bearer","expires_in":3600,"scope":"email fixture-resource"
    }))).expect(1).mount(&server).await;
    let origin: url::Url = server.uri().parse().unwrap();
    let catalog = Arc::new(super::catalog::CatalogService::new(
        credentials.kind.clone(),
        store.clone(),
        credentials.clone(),
        registration,
        origin.clone(),
    ));
    let quota = Arc::new(super::quota::QuotaService::new(
        credentials.kind.clone(),
        store.clone(),
        credentials.clone(),
        catalog.clone(),
        origin,
    ));
    let workers = crate::provider::workers::contributions(
        credentials.clone(),
        catalog.clone(),
        credentials.release.clone(),
        quota,
    )
    .unwrap();
    let refresh = workers
        .into_iter()
        .find(|worker| worker.kind() == WorkerKind::OAuthRefresh)
        .unwrap();
    let WorkerContribution::Registration(refresh) = refresh else {
        panic!("missing OAuth worker");
    };
    let WorkerRunnable::Scheduled { task, .. } = refresh.runnable else {
        panic!("expected scheduled OAuth worker");
    };
    let cancellation = CancellationToken::new();
    task.run_cycle(WorkerCycleContext::new(
        refresh.id,
        None,
        cancellation.clone(),
    ))
    .await
    .unwrap();
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    assert!(store.primary().catalog.lock().unwrap().is_none());

    store.background_refresh.store(false, Ordering::SeqCst);
    catalog.reconcile(&cancellation).await.unwrap();
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    store.background_refresh.store(true, Ordering::SeqCst);
    crate::support::projectless(&server).await;
    Mock::given(path("/v1alpha:fetchConfig"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(crate::support::aicode_config(
                json!({"models":{"model":{"displayName":"Model"}}}),
            )),
        )
        .expect(1)
        .mount(&server)
        .await;
    catalog.reconcile(&cancellation).await.unwrap();
    let revision = store.primary().loaded.lock().unwrap().account.revision();
    let saved = store.primary().catalog.lock().unwrap();
    assert_eq!(saved.as_ref().unwrap().0.revision, revision);
}

#[tokio::test]
async fn failed_exchange_carries_the_catalog_when_recording_retry_backoff() {
    let (server, credentials, store) = fixture().await;
    let registration = credentials.oauth.registration();
    let loaded = attach_registration(&store, &registration);
    let observed_at = {
        let mut catalog = store.primary().catalog.lock().unwrap();
        let (observation, _) = catalog.as_mut().unwrap();
        observation.etag = Some(registration);
        observation.observed_at
    };
    Mock::given(path("/token"))
        .respond_with(ResponseTemplate::new(503))
        .expect(1)
        .mount(&server)
        .await;
    assert!(credentials.refresh_due(&loaded).await.is_err());
    let current = store.primary().loaded.lock().unwrap();
    assert!(current.account.next_refresh_at().is_some());
    assert!(current.account.revision() > loaded.account.revision());
    let catalog = store.primary().catalog.lock().unwrap();
    let (observation, _) = catalog.as_ref().unwrap();
    assert_eq!(observation.revision, current.account.revision());
    assert_eq!(observation.observed_at, observed_at);
}
