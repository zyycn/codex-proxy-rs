//! 验证 OpenAI 账号导入的代理绑定、凭据解析与提交前校验

use std::{
    num::NonZeroU32,
    sync::Arc,
    time::{Duration, SystemTime},
};

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{TimeZone as _, Utc};
use provider_openai::credential::token_client::{
    OpenAiTokenClient, PersonalAccessTokenError, RefreshFailure, TokenClientConfig, TokenPair,
    TokenRefresher, openai_token_client,
};
use provider_openai::credential::{CodexCredentialAdminService, CodexCredentialCodec};
use secrecy::ExposeSecret as _;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header, method, path},
};

use crate::support::{TestLeaseCoordinator, runtime_policy};

struct UnusedRefresher;

struct SuccessfulImportRefresher;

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

#[async_trait]
impl TokenRefresher for UnusedRefresher {
    async fn refresh(&self, _refresh_token: &str) -> Result<TokenPair, RefreshFailure> {
        panic!("a direct access-token import must not refresh its refresh token")
    }
}

#[async_trait]
impl TokenRefresher for SuccessfulImportRefresher {
    async fn refresh(&self, refresh_token: &str) -> Result<TokenPair, RefreshFailure> {
        assert_eq!(refresh_token, "rt-only");
        Ok(TokenPair {
            access_token: Some(test_jwt(serde_json::json!({
                "https://api.openai.com/auth": {"chatgpt_user_id": "refreshed-user"}
            }))),
            refresh_token: None,
            id_token: None,
        })
    }
}

#[tokio::test]
async fn access_token_only_import_keeps_token_without_refresh() {
    let access_token = test_jwt(serde_json::json!({
        "exp": (Utc::now() + chrono::Duration::days(1)).timestamp(),
        "https://api.openai.com/auth": {"chatgpt_user_id": "at-only-user"}
    }));
    let service = CodexCredentialAdminService::new(
        Arc::new(UnusedRefresher),
        Arc::new(TestLeaseCoordinator::default()),
        runtime_policy(),
        Arc::new(crate::RecordingDiagnostics::default()),
    );
    let prepared = service
        .prepare_import_document_with_proxy(
            serde_json::json!({"accounts": [{"credentials": {"access_token": access_token}}]}),
            None,
        )
        .await
        .expect("unexpired AT-only account must import without refresh");

    let account = prepared.accounts().first().expect("one prepared account");
    let runtime = CodexCredentialCodec::decode(&account.credential).expect("stored credential");
    let oauth = runtime.authentication.oauth().expect("OAuth credential");
    assert!(oauth.refresh_token.is_none());
    assert_eq!(account.account.upstream_user_id(), Some("at-only-user"));
}

#[tokio::test]
async fn refresh_token_only_import_exchanges_and_keeps_original_refresh_token() {
    let service = CodexCredentialAdminService::new(
        Arc::new(SuccessfulImportRefresher),
        Arc::new(TestLeaseCoordinator::default()),
        runtime_policy(),
        Arc::new(crate::RecordingDiagnostics::default()),
    );
    let prepared = service
        .prepare_import_document_with_proxy(
            serde_json::json!({"accounts": [{"credentials": {"refresh_token": "rt-only"}}]}),
            None,
        )
        .await
        .expect("RT-only account must import after a successful exchange");

    let account = prepared.accounts().first().expect("one prepared account");
    let runtime = CodexCredentialCodec::decode(&account.credential).expect("stored credential");
    let oauth = runtime.authentication.oauth().expect("OAuth credential");
    assert_eq!(account.account.upstream_user_id(), Some("refreshed-user"));
    assert_eq!(
        oauth
            .refresh_token
            .as_ref()
            .map(|token| token.expose_secret()),
        Some("rt-only")
    );
}

#[tokio::test]
async fn direct_import_persists_opaque_tokens_without_profile_or_token_validation() {
    let service = CodexCredentialAdminService::new(
        Arc::new(UnusedRefresher),
        Arc::new(TestLeaseCoordinator::default()),
        runtime_policy(),
        Arc::new(crate::RecordingDiagnostics::default()),
    );
    let prepared = service
        .prepare_import_document_with_proxy(
            serde_json::json!({
                "accessToken": " ",
                "refreshToken": "",
                "idToken": "not.a.parseable.jwt"
            }),
            None,
        )
        .await
        .expect("opaque direct import must be accepted");

    let account = prepared.accounts().first().expect("one prepared account");
    let runtime = CodexCredentialCodec::decode(&account.credential).expect("stored credential");
    let oauth = runtime.authentication.oauth().expect("OAuth credential");
    assert_eq!(oauth.access_token.expose_secret(), " ");
    assert_eq!(
        oauth
            .refresh_token
            .as_ref()
            .expect("provided refresh token")
            .expose_secret(),
        ""
    );
    assert_eq!(
        oauth
            .id_token
            .as_ref()
            .expect("provided ID token")
            .expose_secret(),
        "not.a.parseable.jwt"
    );
    assert!(account.account.upstream_user_id().is_none());
    assert!(account.account.access_token_expires_at().is_none());
    assert!(account.account.next_refresh_at().is_none());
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
async fn direct_import_projects_access_token_jwt_expiry_without_persisting_refresh_margin() {
    let expires_at = Utc
        .timestamp_opt(2_000_000_000, 0)
        .single()
        .expect("valid test timestamp");
    let access_token = format!(
        "unverified-header.{}.unverified-signature",
        URL_SAFE_NO_PAD.encode(
            serde_json::to_vec(&serde_json::json!({"exp": expires_at.timestamp()}))
                .expect("test JWT payload"),
        )
    );
    let service = CodexCredentialAdminService::new(
        Arc::new(UnusedRefresher),
        Arc::new(TestLeaseCoordinator::default()),
        runtime_policy(),
        Arc::new(crate::RecordingDiagnostics::default()),
    );
    let prepared = service
        .prepare_import_document_with_proxy(
            serde_json::json!({
                "accessToken": access_token,
                "refreshToken": "refresh-token"
            }),
            None,
        )
        .await
        .expect("direct JWT import must be accepted");

    let account = prepared.accounts().first().expect("one prepared account");
    assert_eq!(
        account
            .account
            .access_token_expires_at()
            .map(chrono::DateTime::<Utc>::from),
        Some(expires_at)
    );
    assert!(account.account.next_refresh_at().is_none());
}

#[tokio::test]
async fn expired_access_token_without_refresh_token_is_not_imported() {
    let access_token = test_jwt(serde_json::json!({
        "exp": 1_600_000_000,
        "https://api.openai.com/auth": {"chatgpt_user_id": "expired-user"}
    }));
    let service = CodexCredentialAdminService::new(
        Arc::new(UnusedRefresher),
        Arc::new(TestLeaseCoordinator::default()),
        runtime_policy(),
        Arc::new(crate::RecordingDiagnostics::default()),
    );
    let result = service
        .prepare_import_document_with_proxy(serde_json::json!({"accessToken": access_token}), None)
        .await;

    assert!(matches!(
        result,
        Err(provider_openai::credential::CodexCredentialAdminError::InvalidCredential)
    ));
}

fn test_jwt(payload: serde_json::Value) -> String {
    format!(
        "unverified-header.{}.unverified-signature",
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).expect("test JWT payload"))
    )
}

fn pat_service(server: &MockServer) -> CodexCredentialAdminService {
    let client = openai_token_client(
        TokenClientConfig {
            client_id: "test-public-client".to_owned(),
            token_endpoint: format!("{}/oauth/token", server.uri()),
        },
        provider_openai::profile::CodexWireProfileState::new(Default::default()),
        runtime_policy(),
    )
    .expect("auth client");
    CodexCredentialAdminService::new(
        Arc::new(UnusedRefresher),
        Arc::new(TestLeaseCoordinator::default()),
        runtime_policy(),
        Arc::new(crate::RecordingDiagnostics::default()),
    )
    .with_personal_access_token_client(Arc::new(client))
}

fn pat_identity() -> serde_json::Value {
    serde_json::json!({
        "email": "pat@example.com",
        "chatgpt_user_id": "pat-user",
        "chatgpt_account_id": "pat-workspace",
        "chatgpt_plan_type": "team",
        "chatgpt_account_is_fedramp": false
    })
}

#[tokio::test]
async fn pat_import_verifies_identity_and_becomes_schedulable_without_oauth_refresh_fields() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/accounts/v1/user-auth-credential/whoami"))
        .and(header("authorization", "Bearer at-test-token"))
        .and(header("accept", "application/json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(pat_identity()))
        .expect(1)
        .mount(&server)
        .await;
    let service = pat_service(&server);
    let prepared = service
        .prepare_import_document_with_proxy(
            serde_json::json!({
                "accounts": [{
                    "platform": "openai", "type": "codex", "name": "team PAT",
                    "access_token": "  at-test-token  ",
                    "refresh_token": "unrelated-refresh-token",
                    "id_token": test_jwt(serde_json::json!({
                        "https://api.openai.com/auth": {"chatgpt_user_id": "untrusted-jwt-user"}
                    })),
                    "account_id": "untrusted-document-account",
                    "email": "untrusted-document@example.com",
                    "planType": "untrusted-plan", "expires_at": "2000-01-01T00:00:00Z"
                }]
            }),
            None,
        )
        .await
        .expect("PAT import without a document user ID");
    let prepared = &prepared.accounts()[0];
    let account = &prepared.account;
    assert_eq!(account.upstream_user_id(), Some("pat-user"));
    assert_eq!(account.upstream_account_id(), Some("pat-workspace"));
    assert_eq!(account.email(), Some("pat@example.com"));
    assert_eq!(account.plan_type(), Some("team"));
    assert_eq!(account.name(), "team PAT");
    assert_eq!(
        account.credential_state(),
        gateway_core::account::CredentialState::Ready
    );
    assert_eq!(
        account.status_projection(SystemTime::now(), None).status,
        gateway_core::account::AccountStatus::Normal
    );
    assert!(!account.has_refresh_token());
    assert!(account.access_token_expires_at().is_none());
    assert!(account.next_refresh_at().is_none());
    let runtime = CodexCredentialCodec::decode(&prepared.credential).expect("stored PAT");
    let secret = runtime
        .authentication
        .oauth()
        .expect("shared Bearer transport");
    assert_eq!(secret.access_token.expose_secret(), "at-test-token");
    assert!(secret.refresh_token.is_none());
    assert!(secret.id_token.is_none());
    let now = SystemTime::now();
    let refresh_query = gateway_core::account::ProviderRefreshQuery::new(
        account.provider().clone(),
        now + Duration::from_secs(86_400),
        now + Duration::from_secs(86_400),
        now,
        Vec::new(),
        NonZeroU32::new(1).expect("nonzero limit"),
    );
    assert!(!refresh_query.contains(account));
    let requests = server.received_requests().await.expect("requests");
    assert_eq!(requests[0].headers["originator"], "Codex Desktop");
    assert!(!requests[0].headers.contains_key("chatgpt-account-id"));
}

#[tokio::test]
async fn pat_import_times_out_without_falling_back_to_document_identity() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(pat_identity())
                .set_delay(Duration::from_secs(2)),
        )
        .mount(&server)
        .await;
    let client = OpenAiTokenClient::new(
        reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_millis(100))
            .build()
            .expect("short-lived test client"),
        TokenClientConfig {
            client_id: "test-public-client".to_owned(),
            token_endpoint: format!("{}/oauth/token", server.uri()),
        },
        provider_openai::profile::CodexWireProfileState::new(Default::default()),
        runtime_policy(),
    );
    let service = CodexCredentialAdminService::new(
        Arc::new(UnusedRefresher),
        Arc::new(TestLeaseCoordinator::default()),
        runtime_policy(),
        Arc::new(crate::RecordingDiagnostics::default()),
    )
    .with_personal_access_token_client(Arc::new(client));
    let error = service
        .prepare_import_document_with_proxy(
            serde_json::json!({
                "accessToken": "at-timeout-token", "userId": "untrusted-user"
            }),
            None,
        )
        .await
        .expect_err("timeout must abort PAT import");
    assert_eq!(
        error,
        provider_openai::credential::CodexCredentialAdminError::PersonalAccessToken(
            PersonalAccessTokenError::Unavailable
        )
    );
}

#[tokio::test]
async fn pat_import_requires_a_validation_client() {
    let service = CodexCredentialAdminService::new(
        Arc::new(UnusedRefresher),
        Arc::new(TestLeaseCoordinator::default()),
        runtime_policy(),
        Arc::new(crate::RecordingDiagnostics::default()),
    );
    let error = service
        .prepare_import_document_with_proxy(
            serde_json::json!({
                "accessToken": "at-test-token", "userId": "untrusted-user"
            }),
            None,
        )
        .await
        .expect_err("PAT cannot be imported without validation");
    assert_eq!(
        error,
        provider_openai::credential::CodexCredentialAdminError::PersonalAccessToken(
            PersonalAccessTokenError::Unavailable
        )
    );
}

#[tokio::test]
async fn pat_auth_json_import_and_cpr_round_trip_preserve_a_token_without_email() {
    use gateway_core::account::{LoadedCredential, ProviderAccount};
    use provider_openai::credential::CodexCredentialAdmin;

    let server = MockServer::start().await;
    let mut identity = pat_identity();
    identity.as_object_mut().expect("object").remove("email");
    Mock::given(method("GET"))
        .and(path("/api/accounts/v1/user-auth-credential/whoami"))
        .respond_with(ResponseTemplate::new(200).set_body_json(identity))
        .expect(2)
        .mount(&server)
        .await;
    let service = pat_service(&server);
    let imported = service
        .prepare_import_document_with_proxy(
            serde_json::json!({
                "auth_mode": "personalAccessToken", "personal_access_token": "at-test-token"
            }),
            None,
        )
        .await
        .expect("official PAT auth.json");
    let policy = gateway_core::account::AccountModelAccess::new(
        gateway_core::account::AccountModelAccessMode::Allowlist,
        vec!["test-luna".to_owned()],
    )
    .expect("policy");
    let prepared = imported.into_accounts().remove(0);
    assert!(prepared.account.email().is_none());
    let account = ProviderAccount::new(
        prepared.account.id().clone(),
        prepared.account.provider().clone(),
        String::new(),
        prepared.account.upstream_user_id().map(str::to_owned),
        prepared.account.authentication_kind().to_owned(),
        prepared.account.revision(),
        prepared.account.access_token_expires_at(),
    )
    .with_profile(
        None,
        prepared.account.upstream_account_id().map(str::to_owned),
        prepared.account.plan_type().map(str::to_owned),
    )
    .with_model_access(policy.clone());
    let exported = CodexCredentialAdmin
        .format_cpr_export(vec![LoadedCredential {
            account,
            credential: prepared.credential,
        }])
        .expect("export PAT using the existing credential schema");
    let document = serde_json::to_value(exported).expect("export JSON");
    assert_eq!(document["accounts"][0]["label"], "");
    assert!(document["accounts"][0].get("createdAt").is_none());
    let imported = service
        .prepare_import_document_with_proxy(document, None)
        .await
        .expect("re-import verifies PAT again");
    assert_eq!(
        imported.accounts()[0].account.upstream_user_id(),
        Some("pat-user")
    );
    assert!(!imported.accounts()[0].account.has_refresh_token());
    assert_eq!(imported.accounts()[0].model_access.as_ref(), Some(&policy));
}

#[tokio::test]
async fn pat_import_fails_closed_for_rejection_and_unavailable_upstream_without_leaking_secrets() {
    for (status, expected) in [
        (401, PersonalAccessTokenError::Rejected),
        (403, PersonalAccessTokenError::Rejected),
        (429, PersonalAccessTokenError::Unavailable),
        (500, PersonalAccessTokenError::Unavailable),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(status).set_body_string("pat-response-secret-marker"),
            )
            .expect(1)
            .mount(&server)
            .await;
        let error = pat_service(&server)
            .prepare_import_document_with_proxy(
                serde_json::json!({
                    "accessToken": "at-request-secret-marker", "userId": "document-user"
                }),
                None,
            )
            .await
            .expect_err("no account may be prepared after failed validation");
        assert_eq!(
            error,
            provider_openai::credential::CodexCredentialAdminError::PersonalAccessToken(expected)
        );
        let message = format!("{error} {error:?}");
        assert!(!message.contains("pat-response-secret-marker"));
        assert!(!message.contains("at-request-secret-marker"));
    }
}

#[tokio::test]
async fn pat_import_rejects_missing_or_invalid_whoami_identity_fields() {
    for field in [
        "chatgpt_user_id",
        "chatgpt_account_id",
        "chatgpt_plan_type",
        "chatgpt_account_is_fedramp",
    ] {
        for value in [
            None,
            Some(serde_json::json!("")),
            Some(serde_json::json!(null)),
        ] {
            let server = MockServer::start().await;
            let mut identity = pat_identity();
            if let Some(value) = value {
                identity[field] = value;
            } else {
                identity.as_object_mut().expect("object").remove(field);
            }
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(200).set_body_json(identity))
                .expect(1)
                .mount(&server)
                .await;
            let error = pat_service(&server)
                .prepare_import_document_with_proxy(
                    serde_json::json!({
                        "access_token": "at-test-token", "user_id": "not-a-fallback"
                    }),
                    None,
                )
                .await
                .expect_err("malformed whoami must not fall back to document identity");
            assert_eq!(
                error,
                provider_openai::credential::CodexCredentialAdminError::PersonalAccessToken(
                    PersonalAccessTokenError::InvalidResponse
                )
            );
        }
    }
}

#[tokio::test]
async fn pat_import_rejects_invalid_json_and_oversized_chunked_success_bodies() {
    for body in ["not-json-secret-marker".to_owned(), "x".repeat(70 * 1024)] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("transfer-encoding", "chunked")
                    .set_body_string(body),
            )
            .expect(1)
            .mount(&server)
            .await;
        let error = pat_service(&server)
            .prepare_import_document_with_proxy(
                serde_json::json!({"accessToken": "at-test-token"}),
                None,
            )
            .await
            .expect_err("invalid body");
        assert_eq!(
            error,
            provider_openai::credential::CodexCredentialAdminError::PersonalAccessToken(
                PersonalAccessTokenError::InvalidResponse
            )
        );
        assert!(!format!("{error:?}").contains("secret-marker"));
    }
}

#[tokio::test]
async fn pat_import_does_not_follow_redirects_or_forward_bearer_to_another_endpoint() {
    let server = MockServer::start().await;
    let destination = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", destination.uri()))
        .expect(1)
        .mount(&server)
        .await;
    let error = pat_service(&server)
        .prepare_import_document_with_proxy(
            serde_json::json!({"accessToken": "at-test-token"}),
            None,
        )
        .await
        .expect_err("redirects are not accepted");
    assert_eq!(
        error,
        provider_openai::credential::CodexCredentialAdminError::PersonalAccessToken(
            PersonalAccessTokenError::Unavailable
        )
    );
    assert!(
        destination
            .received_requests()
            .await
            .expect("redirect target")
            .is_empty()
    );
}

#[tokio::test]
async fn pat_import_rejects_malformed_tokens_before_sending_a_request() {
    let server = MockServer::start().await;
    let service = pat_service(&server);
    for token in ["at-", "at-has space", "at-has\nnewline", "at-has\0control"] {
        let error = service
            .prepare_import_document_with_proxy(serde_json::json!({"accessToken": token}), None)
            .await
            .expect_err("invalid PAT");
        assert_eq!(
            error,
            provider_openai::credential::CodexCredentialAdminError::PersonalAccessToken(
                PersonalAccessTokenError::InvalidToken
            )
        );
    }
    assert!(
        server
            .received_requests()
            .await
            .expect("requests")
            .is_empty()
    );
}

#[tokio::test]
async fn ordinary_jwt_import_does_not_call_pat_whoami_even_when_client_is_configured() {
    let server = MockServer::start().await;
    let jwt = test_jwt(
        serde_json::json!({"https://api.openai.com/auth": {"chatgpt_user_id": "jwt-user"}}),
    );
    let imported = pat_service(&server)
        .prepare_import_document_with_proxy(
            serde_json::json!({
                "accessToken": jwt, "refreshToken": "jwt-refresh", "userId": "untrusted"
            }),
            None,
        )
        .await
        .expect("existing JWT behavior");
    assert_eq!(
        imported.accounts()[0].account.upstream_user_id(),
        Some("jwt-user")
    );
    assert!(imported.accounts()[0].account.has_refresh_token());
    assert!(
        server
            .received_requests()
            .await
            .expect("requests")
            .is_empty()
    );
}

#[tokio::test]
async fn oauth_import_uses_official_chatgpt_access_token_claims() {
    let access_token = test_jwt(serde_json::json!({
        "email": "top-level@example.com",
        "https://api.openai.com/profile": {"email": "profile@example.com"},
        "https://api.openai.com/auth": {
            "chatgpt_plan_type": "pro",
            "chatgpt_user_id": "chatgpt-user",
            "user_id": "fallback-user",
            "chatgpt_account_id": "chatgpt-account"
        }
    }));
    let service = CodexCredentialAdminService::new(
        Arc::new(UnusedRefresher),
        Arc::new(TestLeaseCoordinator::default()),
        runtime_policy(),
        Arc::new(crate::RecordingDiagnostics::default()),
    );
    let prepared = service
        .prepare_import_document_with_proxy(
            serde_json::json!({
                "accessToken": access_token
            }),
            None,
        )
        .await
        .expect("official access token claims are accepted");

    let account = &prepared.accounts().first().expect("one account").account;
    assert_eq!(account.upstream_user_id(), Some("chatgpt-user"));
    assert_eq!(account.upstream_account_id(), Some("chatgpt-account"));
    assert_eq!(account.email(), Some("top-level@example.com"));
    assert_eq!(account.plan_type(), Some("pro"));
}

#[tokio::test]
async fn oauth_import_uses_official_plan_alias_projection_and_user_id_fallback() {
    let access_token = test_jwt(serde_json::json!({
        "https://api.openai.com/auth": {
            "chatgpt_plan_type": "hc",
            "user_id": "fallback-user",
            "chatgpt_account_is_fedramp": false
        }
    }));
    let service = CodexCredentialAdminService::new(
        Arc::new(UnusedRefresher),
        Arc::new(TestLeaseCoordinator::default()),
        runtime_policy(),
        Arc::new(crate::RecordingDiagnostics::default()),
    );
    let prepared = service
        .prepare_import_document_with_proxy(
            serde_json::json!({
                "accessToken": access_token
            }),
            None,
        )
        .await
        .expect("official plan alias and user ID fallback are accepted");

    let account = &prepared.accounts().first().expect("one account").account;
    assert_eq!(account.upstream_user_id(), Some("fallback-user"));
    assert_eq!(account.plan_type(), Some("enterprise"));
}

#[tokio::test]
async fn oauth_import_should_preserve_pro_max_and_future_plan_claims() {
    let service = CodexCredentialAdminService::new(
        Arc::new(UnusedRefresher),
        Arc::new(TestLeaseCoordinator::default()),
        runtime_policy(),
        Arc::new(crate::RecordingDiagnostics::default()),
    );
    for plan in ["prolite", "pro", "promax", "future_plan"] {
        let access_token = test_jwt(serde_json::json!({"https://api.openai.com/auth":{
            "chatgpt_user_id":"plan-user", "chatgpt_plan_type":plan
        }}));
        let prepared = service
            .prepare_import_document_with_proxy(
                serde_json::json!({"accessToken":access_token}),
                None,
            )
            .await
            .unwrap();
        assert_eq!(prepared.accounts()[0].account.plan_type(), Some(plan));
    }
}

#[tokio::test]
async fn oauth_import_uses_id_token_then_access_token_for_missing_claims() {
    let id_token = test_jwt(serde_json::json!({
        "https://api.openai.com/profile": {"email": "id-token@example.com"},
        "https://api.openai.com/auth": {"chatgpt_user_id": "id-token-user"}
    }));
    let access_token = test_jwt(serde_json::json!({
        "email": "access-token@example.com",
        "https://api.openai.com/auth": {
            "chatgpt_plan_type": "plus",
            "chatgpt_user_id": "access-token-user",
            "chatgpt_account_id": "access-token-account"
        }
    }));
    let service = CodexCredentialAdminService::new(
        Arc::new(UnusedRefresher),
        Arc::new(TestLeaseCoordinator::default()),
        runtime_policy(),
        Arc::new(crate::RecordingDiagnostics::default()),
    );
    let prepared = service
        .prepare_import_document_with_proxy(
            serde_json::json!({
                "accessToken": access_token,
                "idToken": id_token
            }),
            None,
        )
        .await
        .expect("ID token and access token claims are accepted");

    let account = &prepared.accounts().first().expect("one account").account;
    assert_eq!(account.upstream_user_id(), Some("id-token-user"));
    assert_eq!(account.upstream_account_id(), Some("access-token-account"));
    assert_eq!(account.email(), Some("id-token@example.com"));
    assert_eq!(account.plan_type(), Some("plus"));
}

#[tokio::test]
async fn oauth_import_does_not_use_top_level_identity_fields() {
    let access_token = test_jwt(serde_json::json!({"exp": 2_000_000_000_i64}));
    let service = CodexCredentialAdminService::new(
        Arc::new(UnusedRefresher),
        Arc::new(TestLeaseCoordinator::default()),
        runtime_policy(),
        Arc::new(crate::RecordingDiagnostics::default()),
    );
    let prepared = service
        .prepare_import_document_with_proxy(
            serde_json::json!({
                "accessToken": access_token,
                "userId": "untrusted-user",
                "accountId": "untrusted-account",
                "email": "untrusted@example.com",
                "planType": "pro"
            }),
            None,
        )
        .await
        .expect("token without identity claims remains importable");

    let account = &prepared.accounts().first().expect("one account").account;
    assert!(account.upstream_user_id().is_none());
    assert!(account.upstream_account_id().is_none());
    assert!(account.email().is_none());
    assert!(account.plan_type().is_none());
}

#[tokio::test]
async fn oauth_import_requires_access_or_refresh_token() {
    let service = CodexCredentialAdminService::new(
        Arc::new(UnusedRefresher),
        Arc::new(TestLeaseCoordinator::default()),
        runtime_policy(),
        Arc::new(crate::RecordingDiagnostics::default()),
    );
    for document in [
        serde_json::json!({}),
        serde_json::json!({"accessToken": null, "refreshToken": null}),
        serde_json::json!({"idToken": "header.payload.signature"}),
    ] {
        let error = service
            .prepare_import_document_with_proxy(document, None)
            .await
            .expect_err("access or refresh token is required");

        assert_eq!(
            error,
            provider_openai::credential::CodexCredentialAdminError::InvalidCredential
        );
    }
}

#[tokio::test]
async fn pat_import_uses_account_proxy_without_direct_fallback() {
    for (status, use_default) in [(200, false), (503, false), (200, true), (503, true)] {
        let origin = MockServer::start().await;
        let proxy = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/accounts/v1/user-auth-credential/whoami"))
            .and(header("authorization", "Bearer at-proxy-token"))
            .respond_with(ResponseTemplate::new(status).set_body_json(pat_identity()))
            .expect(1)
            .mount(&proxy)
            .await;
        let default_proxy = gateway_core::account::OutboundProxy::parse(&proxy.uri()).unwrap();
        let mut document = serde_json::json!({"accessToken": "at-proxy-token"});
        if !use_default {
            document["outboundProxyUrl"] = serde_json::json!(proxy.uri());
        }
        let imported = pat_service(&origin)
            .prepare_import_document_with_proxy(document, use_default.then_some(&default_proxy))
            .await;
        if status == 200 {
            let prepared = imported.expect("PAT validated through account proxy");
            assert_eq!(
                prepared.accounts()[0].account.upstream_user_id(),
                Some("pat-user")
            );
            assert!(prepared.accounts()[0].account.outbound_proxy().is_some());
        } else {
            assert!(imported.is_err(), "proxy failure must abort PAT import");
        }
        assert!(
            origin
                .received_requests()
                .await
                .expect("origin requests")
                .is_empty()
        );
    }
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
