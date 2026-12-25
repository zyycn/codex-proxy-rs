//! OpenAI 导入时的令牌交换、身份来源与上游验证

use std::{
    num::NonZeroU32,
    sync::Arc,
    time::{Duration, SystemTime},
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{TimeZone as _, Utc};
use provider_openai::credential::token_client::{
    OpenAiTokenClient, PersonalAccessTokenError, TokenClientConfig, openai_token_client,
};
use provider_openai::credential::{CodexCredentialAdminService, CodexCredentialCodec};
use secrecy::ExposeSecret as _;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header, method, path},
};

use super::{SuccessfulImportRefresher, UnusedRefresher, test_jwt};
use crate::support::{TestLeaseCoordinator, runtime_policy};

#[tokio::test]
async fn access_token_only_import_manages_devices_without_a_workspace_or_refresh() {
    use gateway_admin::model::account_devices::DeviceSignOut;
    use gateway_core::account::ProviderAccountStore as _;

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

    let account = prepared.into_accounts().remove(0);
    let runtime = CodexCredentialCodec::decode(&account.credential).expect("stored credential");
    let oauth = runtime.authentication.oauth().expect("OAuth credential");
    assert!(oauth.refresh_token.is_none());
    assert_eq!(account.account.upstream_user_id(), Some("at-only-user"));
    assert!(account.account.upstream_account_id().is_none());

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/backend-api/accounts/sessions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "devices": [
                {"session_id": "current", "is_current_device": true},
                {"session_id": "other", "is_current_device": false}
            ]
        })))
        .up_to_n_times(2)
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/backend-api/accounts/sessions/revoke"))
        .and(wiremock::matchers::body_json(
            serde_json::json!({"session_id":"other"}),
        ))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/backend-api/accounts/sessions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "devices": [{"session_id": "current", "is_current_device": true}]
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/backend-api/accounts/logout_all"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let store = Arc::new(crate::support::MemoryAccountStore::default());
    let id = account.account.id().clone();
    store.create_account(account).await.unwrap();
    let admin = crate::admin::initialized_test_bundle(store, server.uri())
        .await
        .admin;
    let list = admin.devices(&id).await.unwrap();
    assert_eq!(list.devices.len(), 2);
    assert!(!list.devices[0].can_sign_out);
    assert!(list.devices[1].can_sign_out);
    let operation = DeviceSignOut::One(list.devices[1].id.clone());
    let result = admin
        .sign_out_devices(&id, &list.version, operation)
        .await
        .unwrap();
    assert_eq!(result.completed, 1);
    assert!(result.problem.is_none());
    let all = admin
        .sign_out_devices(&id, &list.version, DeviceSignOut::All)
        .await
        .unwrap();
    assert!(all.all_requested);
    assert!(all.problem.is_none());
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 5);
    assert!(requests[4].body.is_empty());
    for request in requests {
        assert_eq!(
            request.headers["authorization"],
            format!("Bearer {access_token}")
        );
        assert!(!request.headers.contains_key("chatgpt-account-id"));
    }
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
        .and(header("accept", "*/*"))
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
                    "chatgpt_account_is_fedramp": true,
                    "pat_fedramp": true,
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
    assert!(!secret.pat_fedramp);
    assert!(secret.refresh_token.is_none());
    assert!(secret.id_token.is_none());
    let now = SystemTime::now();
    let refresh_query = gateway_core::account::ProviderRefreshQuery::new(
        account.provider().clone(),
        now + Duration::from_secs(86_400),
        now + Duration::from_secs(86_400),
        now,
        NonZeroU32::new(1).expect("nonzero limit"),
    );
    assert!(!refresh_query.contains(account));
    let requests = server.received_requests().await.expect("requests");
    assert_eq!(requests[0].headers["originator"], "Codex Desktop");
    for name in [
        "chatgpt-account-id",
        "version",
        "x-openai-fedramp",
        "cookie",
    ] {
        assert!(!requests[0].headers.contains_key(name), "whoami: {name}");
    }
}

#[tokio::test]
async fn pat_fedramp_routing_follows_verified_token_until_replaced() {
    use gateway_core::account::ProviderAccountStore as _;

    let server = MockServer::start().await;
    let disguised = format!(
        "at-{}",
        test_jwt(serde_json::json!({
            "https://api.openai.com/auth": {"chatgpt_account_is_fedramp": true}
        }))
    );
    for (token, fedramp) in [("at-verified", true), (disguised.as_str(), false)] {
        let mut identity = pat_identity();
        identity["chatgpt_account_is_fedramp"] = serde_json::json!(fedramp);
        Mock::given(path("/api/accounts/v1/user-auth-credential/whoami"))
            .and(header("authorization", format!("Bearer {token}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(identity))
            .expect(1)
            .mount(&server)
            .await;
    }
    Mock::given(path("/api/codex/profiles/me"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"profile":{}, "stats":{}})),
        )
        .expect(3)
        .mount(&server)
        .await;
    let service = pat_service(&server);
    let imported = service
        .prepare_import_document_with_proxy(serde_json::json!({"accessToken": "at-verified"}), None)
        .await
        .unwrap()
        .into_accounts()
        .remove(0);
    let account = imported.account.clone();
    let store = Arc::new(crate::support::MemoryAccountStore::default());
    store.create_account(imported).await.unwrap();
    let admin = crate::admin::initialized_test_bundle(store.clone(), server.uri())
        .await
        .admin;
    admin.profile_statistics(account.id()).await.unwrap();
    store
        .repository()
        .rotate_refreshed_oauth_secret(
            &account,
            crate::support::secret("replacement-token"),
            None,
            None,
        )
        .await
        .unwrap();
    admin.profile_statistics(account.id()).await.unwrap();
    let second = service
        .prepare_import_document_with_proxy(serde_json::json!({"accessToken": disguised}), None)
        .await
        .unwrap()
        .into_accounts()
        .remove(0);
    let second_id = second.account.id().clone();
    store.create_account(second).await.unwrap();
    admin.profile_statistics(&second_id).await.unwrap();
    let requests = server.received_requests().await.unwrap();
    let [whoami, original, replacement, second_whoami, regular] = requests.as_slice() else {
        panic!("expected two verifications and three profile requests")
    };
    for request in [whoami, second_whoami, regular] {
        assert!(!request.headers.contains_key("x-openai-fedramp"));
    }
    assert_eq!(original.headers["authorization"], "Bearer at-verified");
    assert_eq!(original.headers["x-openai-fedramp"], "true");
    assert_eq!(
        replacement.headers["authorization"],
        "Bearer replacement-token"
    );
    assert!(!replacement.headers.contains_key("x-openai-fedramp"));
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
    identity["chatgpt_account_is_fedramp"] = serde_json::json!(true);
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
    let credentials = &document["accounts"][0]["credentials"];
    assert!(credentials.get("patFedramp").is_none());
    assert!(credentials.get("pat_fedramp").is_none());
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
