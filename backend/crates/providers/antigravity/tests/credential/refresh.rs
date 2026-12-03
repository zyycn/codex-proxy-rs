//! OAuth 续期保留资源服务拒绝，旧凭据反馈不能污染新授权

use super::documents_tests::fixture;
use gateway_core::account::{AccountErrorReason, CredentialState, PlaintextCredential};
use serde_json::json;
use wiremock::{Mock, ResponseTemplate, matchers::path};

#[tokio::test]
async fn token_refresh_preserves_a_denial_recorded_while_refresh_was_in_flight() {
    let (server, credentials, store) = fixture().await;
    let loaded = {
        let mut loaded = store.primary().loaded.lock().unwrap();
        let mut material = loaded.credential.expose_to_provider().clone();
        material.insert(
            "registration".into(),
            json!(credentials.oauth.registration()),
        );
        loaded.credential = PlaintextCredential::new(material);
        loaded.clone()
    };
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
    let prepared = credentials.refresh_current(&loaded).await.unwrap();
    assert!(prepared.facts().preserve_credential_state);
    drop(prepared);
    let revision = credentials.refresh_due(&loaded).await.unwrap();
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
