//! OpenAI 文件格式、代理绑定与 API Key 连接参数的导入导出

use std::sync::Arc;

use provider_openai::credential::{CodexCredentialAdminService, CodexCredentialCodec};
use secrecy::ExposeSecret as _;

use super::{UnusedRefresher, test_jwt};
use crate::support::{TestLeaseCoordinator, runtime_policy};

#[tokio::test]
async fn sub2api_import_resolves_distinct_proxy_bindings_and_encodes_credentials() {
    let service = CodexCredentialAdminService::new(
        Arc::new(UnusedRefresher),
        Arc::new(TestLeaseCoordinator::default()),
        runtime_policy(),
        Arc::new(crate::RecordingDiagnostics::default()),
    );
    let prepared = service.prepare_import_document_with_proxy(serde_json::json!({"data": {
        "accounts": [
            {"name": "a", "platform": "openai", "type": "oauth", "proxy_key": "a", "credentials": {"access_token": test_jwt(serde_json::json!({"https://api.openai.com/auth": {"chatgpt_user_id": "user-a"}}))}},
            {"name": "b", "platform": "openai", "type": "oauth", "proxy_key": "b", "credentials": {"access_token": test_jwt(serde_json::json!({"https://api.openai.com/auth": {"chatgpt_user_id": "user-b"}}))}},
            {"name": "direct", "platform": "openai", "type": "oauth", "credentials": {"access_token": test_jwt(serde_json::json!({"https://api.openai.com/auth": {"chatgpt_user_id": "user-c"}}))}}
        ],
        "proxies": [
            {"proxy_key": "a", "protocol": "http", "host": "127.0.0.1", "port": 18080, "username": "user@a", "password": "p:a/ss", "status": "active"},
            {"proxy_key": "b", "protocol": "socks5", "host": "::1", "port": 1080, "status": "active", "fallback_mode": "none"}
        ]
    }}), None).await.unwrap();
    assert_eq!(prepared.accounts().len(), 3);
    let first = prepared.accounts()[0].account.outbound_proxy().unwrap();
    assert_eq!(first.endpoint(), "http://127.0.0.1:18080/");
    assert!(first.expose_url().contains("user%40a:p%3Aa%2Fss@"));
    assert_eq!(
        prepared.accounts()[1]
            .account
            .outbound_proxy()
            .unwrap()
            .endpoint(),
        "socks5h://[::1]:1080"
    );
    assert!(prepared.accounts()[2].account.outbound_proxy().is_none());
    assert!(!format!("{prepared:?}").contains("p:a/ss"));
}

#[tokio::test]
async fn import_default_proxy_preserves_explicit_account_exits() {
    let service = CodexCredentialAdminService::new(
        Arc::new(UnusedRefresher),
        Arc::new(TestLeaseCoordinator::default()),
        runtime_policy(),
        Arc::new(crate::RecordingDiagnostics::default()),
    );
    let default_proxy =
        gateway_core::account::OutboundProxy::parse("http://default.example:8080").unwrap();
    for (field, value, expected) in [
        (
            None,
            serde_json::Value::Null,
            Some("http://default.example:8080/"),
        ),
        (
            Some("outboundProxyUrl"),
            serde_json::json!("socks5h://override.example:1080"),
            Some("socks5h://override.example:1080"),
        ),
        (Some("outbound_proxy_url"), serde_json::json!(""), None),
        (Some("outboundProxyUrl"), serde_json::Value::Null, None),
        (Some("proxy_key"), serde_json::Value::Null, None),
    ] {
        let mut account = serde_json::json!({"access_token": test_jwt(serde_json::json!({
            "https://api.openai.com/auth": {"chatgpt_user_id": "default-proxy-user"}
        }))});
        if let Some(field) = field {
            account[field] = value;
        }
        let prepared = service
            .prepare_import_document_with_proxy(
                serde_json::json!({"data": {"accounts": [account]}}),
                Some(&default_proxy),
            )
            .await
            .unwrap();
        assert_eq!(
            prepared.accounts()[0]
                .account
                .outbound_proxy()
                .map(|proxy| proxy.endpoint())
                .as_deref(),
            expected
        );
    }
}

#[tokio::test]
async fn sub2api_invalid_proxy_bindings_are_rejected_before_any_token_refresh() {
    let service = CodexCredentialAdminService::new(
        Arc::new(UnusedRefresher),
        Arc::new(TestLeaseCoordinator::default()),
        runtime_policy(),
        Arc::new(crate::RecordingDiagnostics::default()),
    );
    let proxy = serde_json::json!({"proxy_key": "bound", "protocol": "http", "host": "127.0.0.1", "port": 18080, "status": "active"});
    let mut cases = vec![
        serde_json::json!([]),
        serde_json::json!([proxy.clone(), proxy.clone()]),
    ];
    for (field, value) in [
        ("status", serde_json::json!("inactive")),
        ("expires_at", serde_json::json!(2000000000)),
        ("fallback_mode", serde_json::json!("direct")),
        ("port", serde_json::json!(0)),
    ] {
        let mut invalid = proxy.clone();
        invalid[field] = value;
        cases.push(serde_json::json!([invalid]));
    }
    for proxies in cases {
        let result = service.prepare_import_document_with_proxy(serde_json::json!({
            "accounts": [
                {"platform": "openai", "type": "oauth", "credentials": {"refresh_token": "must-not-refresh"}},
                {"platform": "openai", "type": "oauth", "proxy_key": "bound", "credentials": {"access_token": "at"}}
            ], "proxies": proxies
        }), None).await;
        assert!(result.is_err());
    }
}

#[tokio::test]
async fn direct_import_rejects_unknown_authentication_even_with_oauth_tokens() {
    let service = CodexCredentialAdminService::new(
        Arc::new(UnusedRefresher),
        Arc::new(TestLeaseCoordinator::default()),
        runtime_policy(),
        Arc::new(crate::RecordingDiagnostics::default()),
    );
    for field in ["authentication_kind", "authenticationKind"] {
        let value = serde_json::json!({
            (field): "unknown",
            "access_token": "synthetic-access-token",
        });
        assert!(
            service
                .prepare_import_document_with_proxy(value, None)
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn direct_import_accepts_snake_case_oauth_token_aliases() {
    let service = CodexCredentialAdminService::new(
        Arc::new(UnusedRefresher),
        Arc::new(TestLeaseCoordinator::default()),
        runtime_policy(),
        Arc::new(crate::RecordingDiagnostics::default()),
    );
    let prepared = service
        .prepare_import_document_with_proxy(
            serde_json::json!({
                "accounts": [{
                    "platform": "openai",
                    "type": "oauth",
                    "credentials": {
                        "access_token": "snake-access-token",
                        "refresh_token": "snake-refresh-token",
                        "id_token": "snake-id-token"
                    }
                }]
            }),
            None,
        )
        .await
        .expect("snake_case OAuth token aliases must be accepted");

    let account = prepared.accounts().first().expect("one prepared account");
    let runtime = CodexCredentialCodec::decode(&account.credential).expect("stored credential");
    let oauth = runtime.authentication.oauth().expect("OAuth credential");
    assert_eq!(
        (
            oauth.access_token.expose_secret(),
            oauth
                .refresh_token
                .as_ref()
                .map(|token| token.expose_secret()),
            oauth.id_token.as_ref().map(|token| token.expose_secret()),
        ),
        (
            "snake-access-token",
            Some("snake-refresh-token"),
            Some("snake-id-token"),
        )
    );
}

#[tokio::test]
async fn api_key_import_export_preserves_target_without_oauth_exchange() {
    use gateway_core::account::LoadedCredential;
    use provider_openai::credential::{CodexCredentialAdmin, CodexCredentialData};
    let service = CodexCredentialAdminService::new(
        Arc::new(UnusedRefresher),
        Arc::new(TestLeaseCoordinator::default()),
        runtime_policy(),
        Arc::new(crate::RecordingDiagnostics::default()),
    );
    for base_url in [
        "https://relay.example/custom/v2",
        "http://10.0.0.7:8080/v1",
        "http://172.18.0.2:8080/v1",
        "http://192.168.1.10:8080/v1",
        "http://[fd00::7]:8080/v1",
        "http://relay:8080/v1",
        "http://remote.example/v1",
    ] {
        let imported = service
            .prepare_import_document_with_proxy(
                serde_json::json!({
                    "provider": "openai",
                    "authentication_kind": "api_key",
                    "name": "relay",
                    "base_url": base_url,
                    "api_key": "sk-test-only"
                }),
                None,
            )
            .await
            .expect("import API account")
            .into_accounts()
            .pop()
            .expect("one account");
        assert_eq!(imported.account.authentication_kind(), "api_key");
        assert!(!imported.account.has_refresh_token());
        assert_eq!(imported.account.upstream_account_id(), None);
        assert!(
            !format!(
                "{:?}",
                CodexCredentialCodec::decode(&imported.credential).unwrap()
            )
            .contains("sk-test-only")
        );
        let document = CodexCredentialAdmin
            .format_cpr_export(vec![LoadedCredential {
                account: imported.account,
                credential: imported.credential,
            }])
            .expect("export")
            .into_json()
            .expect("JSON");
        let restored = service
            .prepare_import_document_with_proxy(document, None)
            .await
            .expect("reimport")
            .into_accounts()
            .pop()
            .unwrap();
        assert_eq!(restored.account.name(), "relay");
        let CodexCredentialData::ApiKey(data) =
            CodexCredentialCodec::decode_complete(&restored.credential).unwrap()
        else {
            panic!("API credential")
        };
        assert_eq!(data.base_url, base_url);
        assert_eq!(data.api_key, "sk-test-only");
        assert_eq!(
            data.transport,
            provider_openai::credential::ResponsesTransport::Http
        );
    }
}

#[tokio::test]
async fn messages_api_key_import_export_preserves_protocol_and_rejects_websocket() {
    use gateway_core::account::LoadedCredential;
    use provider_openai::credential::{ApiKeyProtocol, CodexCredentialAdmin, CodexCredentialData};
    let service = CodexCredentialAdminService::new(
        Arc::new(UnusedRefresher),
        Arc::new(TestLeaseCoordinator::default()),
        runtime_policy(),
        Arc::new(crate::RecordingDiagnostics::default()),
    );
    let document = serde_json::json!({"provider":"openai", "authentication_kind":"api_key", "base_url":"https://api.anthropic.com/v1", "protocol":"messages", "api_key":"sk-test-only", "transport":"http"});
    let imported = service
        .prepare_import_document_with_proxy(document.clone(), None)
        .await
        .unwrap()
        .into_accounts()
        .pop()
        .unwrap();
    assert_eq!(imported.account.name(), "密钥账号");
    let exported = CodexCredentialAdmin
        .format_cpr_export(vec![LoadedCredential {
            account: imported.account,
            credential: imported.credential,
        }])
        .unwrap()
        .into_json()
        .unwrap();
    let restored = service
        .prepare_import_document_with_proxy(exported, None)
        .await
        .unwrap()
        .into_accounts()
        .pop()
        .unwrap();
    let CodexCredentialData::ApiKey(data) =
        CodexCredentialCodec::decode_complete(&restored.credential).unwrap()
    else {
        panic!("API credential");
    };
    assert_eq!(data.protocol, ApiKeyProtocol::Messages);
    assert_eq!(
        serde_json::to_value(data.configuration()).unwrap()["protocol"],
        "messages"
    );
    let mut invalid = document;
    invalid["transport"] = serde_json::json!("prefer_websocket");
    assert!(
        service
            .prepare_import_document_with_proxy(invalid, None)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn api_key_import_rejects_unsafe_urls_and_empty_keys() {
    let service = CodexCredentialAdminService::new(
        Arc::new(UnusedRefresher),
        Arc::new(TestLeaseCoordinator::default()),
        runtime_policy(),
        Arc::new(crate::RecordingDiagnostics::default()),
    );
    for (url, key) in [
        ("ftp://remote.example/v1", "sk-test"),
        ("http://user:password@relay:8080/v1", "sk-test"),
        ("http://relay:8080/v1?token=secret", "sk-test"),
        ("http://relay:8080/v1#fragment", "sk-test"),
        ("https://user:password@example.com", "sk-test"),
        ("https://example.com?token=secret", "sk-test"),
        ("https://example.com/#fragment", "sk-test"),
        ("https://example.com", ""),
        ("https://example.com", "sk-test\r\nx-header: value"),
    ] {
        assert!(service.prepare_import_document_with_proxy(serde_json::json!({"authentication_kind":"api_key","base_url":url,"api_key":key}), None).await.is_err());
    }
    let prepared = service.prepare_import_document_with_proxy(serde_json::json!({"platform":"openai","type":"apikey","credentials":{"base_url":"https://example.com","api_key":"sk-test"}}), None).await.unwrap();
    let value = prepared.accounts()[0].credential.expose_to_provider();
    assert_eq!(
        value.get("base_url"),
        Some(&serde_json::json!("https://example.com/v1"))
    );
}

#[tokio::test]
async fn sub2api_api_key_import_preserves_versioned_and_explicit_responses_paths() {
    let service = CodexCredentialAdminService::new(
        Arc::new(UnusedRefresher),
        Arc::new(TestLeaseCoordinator::default()),
        runtime_policy(),
        Arc::new(crate::RecordingDiagnostics::default()),
    );
    for (base, expected) in [
        ("https://example.com", "https://example.com/v1"),
        ("http://relay:8080", "http://relay:8080/v1"),
        ("http://10.0.0.7:8080/v1", "http://10.0.0.7:8080/v1"),
        ("http://relay:8080/v1/responses", "http://relay:8080/v1"),
        (
            "https://example.com/custom/v4",
            "https://example.com/custom/v4",
        ),
        (
            "https://example.com/custom/responses",
            "https://example.com/custom",
        ),
        ("https://example.com/v1beta", "https://example.com/v1beta"),
    ] {
        let prepared = service.prepare_import_document_with_proxy(serde_json::json!({"platform":"openai","type":"apikey","credentials":{"base_url":base,"api_key":"sk-test","model_mapping":{}}}), None).await.unwrap();
        assert_eq!(
            prepared.accounts()[0]
                .credential
                .expose_to_provider()
                .get("base_url"),
            Some(&serde_json::json!(expected))
        );
    }
    assert!(service.prepare_import_document_with_proxy(serde_json::json!({"platform":"openai","type":"apikey","credentials":{"api_key":"sk-test"},"extra":{"openai_api_key_responses_websockets_v2_mode":"http_bridge"}}), None).await.is_err());
}
