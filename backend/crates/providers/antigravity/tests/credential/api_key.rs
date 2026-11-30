//! 密钥账号的文件、连接配置和凭据更新不经过 OAuth 身份交换

use super::documents_tests::{document, fixture, import};
use gateway_admin::{
    model::{
        Revision,
        provider_credentials::{PrepareCredentialRotation, ProviderExportCredentialInput},
    },
    ports::provider::ProviderAdminErrorKind,
};
use serde_json::json;

#[tokio::test]
async fn api_key_export_reimports_without_identity_or_refresh() {
    let (server, credentials, store) = fixture().await;
    let base = format!("{}/antigravity/v1beta", server.uri());
    let mut imported = credentials
        .prepare_import(import(document(json!({
            "authentication_kind":"api_key","base_url":base,"api_key":"fixture-key","name":"Relay"
        }))))
        .await
        .unwrap();
    let prepared = imported.credentials.remove(0);
    assert!(!prepared.has_refresh_token);
    assert!(prepared.access_token_expires_at.is_none());
    assert!(prepared.upstream_user_id.is_none());
    store.use_api_key(&base);
    let current = store.primary().loaded.lock().unwrap().clone();
    let material = super::api_key::ApiKeyMaterial::load(&current).unwrap();
    let configuration = material.configuration();
    assert_eq!(
        configuration.expose_to_provider().expose_to_provider(),
        json!({"base_url":base}).as_object().unwrap()
    );
    assert_eq!(
        credentials
            .refresh_current(&current)
            .await
            .unwrap_err()
            .kind(),
        ProviderAdminErrorKind::Unsupported
    );
    let mut account = crate::support::account_record();
    account.authentication_kind = "api_key".into();
    account.name = prepared.name;
    let exported = credentials
        .export_credentials(vec![ProviderExportCredentialInput {
            account,
            provider_material: prepared.provider_material,
        }])
        .unwrap();
    assert_eq!(
        exported.document.expose_to_provider().expose_to_provider()["accounts"][0]["name"],
        "Relay"
    );
    let reimported = credentials
        .prepare_import(import(exported.document))
        .await
        .unwrap();
    assert_eq!(reimported.credentials[0].authentication_kind, "api_key");
    assert_eq!(reimported.credentials[0].name, "Relay");
    assert_ne!(reimported.credentials[0].account_id, prepared.account_id);
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn connection_update_retains_secret_and_rejects_stale_revision() {
    let (server, credentials, store) = fixture().await;
    store.use_api_key(&format!("{}/v1beta", server.uri()));
    let mut account = crate::support::account_record();
    account.authentication_kind = "api_key".into();
    let prepared = credentials
        .prepare_rotation(PrepareCredentialRotation {
            replace: false,
            account: account.clone(),
            provider_material: document(
                json!({"base_url":format!("{}/relay/v1beta/",server.uri())}),
            ),
        })
        .await
        .unwrap();
    let (facts, guard) = prepared.into_parts();
    assert_eq!(
        facts
            .provider_material
            .expose_to_provider()
            .expose_to_provider()["api_key"],
        "fixture-key"
    );
    assert!(!facts.has_refresh_token);
    guard.finish();
    account.credential_revision = Revision::new(2).unwrap();
    let error = credentials
        .prepare_rotation(PrepareCredentialRotation {
            replace: false,
            account,
            provider_material: document(json!({"base_url":server.uri(),"api_key":"new-key"})),
        })
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ProviderAdminErrorKind::Conflict);
    assert_eq!(store.active_leases(), 0);
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn invalid_connections_fail_before_any_network_request() {
    let (server, credentials, _) = fixture().await;
    for base in [
        "ftp://host/v1beta",
        "https://user:pass@host/v1beta",
        "https://host/v1beta?key=bad",
        "https://host/v1beta#fragment",
        "https://host/\nv1beta",
    ] {
        assert_eq!(
            credentials
                .prepare_import(import(document(json!({
                    "authentication_kind":"api_key","base_url":base,"api_key":"fixture-key"
                }))))
                .await
                .unwrap_err()
                .kind(),
            ProviderAdminErrorKind::Invalid
        );
    }
    for key in ["", "contains space", "line\nbreak"] {
        assert_eq!(
            credentials
                .prepare_import(import(document(json!({
                    "authentication_kind":"api_key","base_url":server.uri(),"api_key":key
                }))))
                .await
                .unwrap_err()
                .kind(),
            ProviderAdminErrorKind::Invalid
        );
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}
