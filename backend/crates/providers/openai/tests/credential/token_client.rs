//! 验证 OAuth 令牌请求的代理、客户端画像与响应解析边界

use provider_openai::credential::token_client::{
    AuthorizationCodeExchangeError, AuthorizationCodeExchanger, AuthorizationCodeGrant,
    OpenAiTokenClient, RefreshFailure, RefreshReason, TokenClientConfig, TokenRefresher,
};
use secrecy::{ExposeSecret, SecretString};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn account_refresh_checks_egress_before_sending_the_token() {
    let server = MockServer::start().await;
    let store = crate::support::MemoryAccountStore::with_outbound_policy(|_| false);
    let id = gateway_core::account::ProviderAccountId::new("acct_refresh_denied").unwrap();
    let egress = gateway_egress::AccountEgress::new(&store, &id);
    assert!(
        client(&server)
            .refresh_for_account("initial-refresh", RefreshReason::Forced, None, &egress)
            .await
            .is_err()
    );
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn refresh_and_code_exchange_use_the_selected_account_proxy() {
    let direct = MockServer::start().await;
    let proxy_a = MockServer::start().await;
    let proxy_b = MockServer::start().await;
    for (proxy, access) in [(&proxy_a, "exit-a-access"), (&proxy_b, "exit-b-access")] {
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": access,
                "refresh_token": "rotated-refresh",
                "id_token": "header.e30.signature"
            })))
            .expect(2)
            .mount(proxy)
            .await;
    }
    let client = client(&direct);
    for (proxy, expected) in [(&proxy_a, "exit-a-access"), (&proxy_b, "exit-b-access")] {
        let proxy = gateway_core::account::OutboundProxy::parse(&proxy.uri()).unwrap();
        let refreshed = client
            .refresh_with_proxy("initial-refresh", RefreshReason::Forced, Some(&proxy))
            .await
            .unwrap();
        assert_eq!(refreshed.access_token.as_deref(), Some(expected));
        let exchanged = client
            .exchange_with_proxy(
                AuthorizationCodeGrant {
                    code: SecretString::from("test-code"),
                    code_verifier: SecretString::from("test-verifier"),
                },
                Some(&proxy),
            )
            .await
            .unwrap();
        assert_eq!(exchanged.secret.access_token.expose_secret(), expected);
    }
    assert!(direct.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn only_refresh_tracks_global_identity_and_releases_during_oauth() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "audit-access", "refresh_token": "audit-refresh", "id_token": "header.e30.signature"
        })))
        .expect(5)
        .mount(&server)
        .await;
    let profile = provider_openai::profile::CodexWireProfileState::new(Default::default());
    let policy = std::sync::Arc::new(crate::support::RequestProfileRuntimePolicy(
        std::sync::Mutex::new(gateway_core::account::OpaqueProviderData::new(
            Default::default(),
        )),
    ));
    let client = provider_openai::credential::token_client::openai_token_client(
        TokenClientConfig {
            client_id: "audit-client".to_owned(),
            token_endpoint: format!("{}/oauth/token", server.uri()),
        },
        profile.clone(),
        policy.clone(),
    )
    .expect("production auth transport");
    for (core, desktop, build, os_version) in [
        ("1.2.3", "26.800.10000", "8000", "27.0.1"),
        ("1.2.4", "26.901.10000", "8109", "27.0.2"),
    ] {
        *policy.0.lock().unwrap() = gateway_core::account::OpaqueProviderData::new(
            serde_json::json!({
                "client": "desktop", "platform": "macos", "versionMode": "latest",
                "osVersion": os_version
            })
            .as_object()
            .unwrap()
            .clone(),
        );
        profile.update_bundled_release(&provider_openai::profile::CodexBundledReleaseProfile {
            codex_version: core.to_owned(),
            desktop_version: desktop.to_owned(),
            desktop_build: build.to_owned(),
            chromium_major: None,
            verified_at: chrono::Utc::now(),
        });
        client
            .refresh("audit-refresh", RefreshReason::Forced)
            .await
            .expect("refresh");
        client
            .exchange_authorization_code(AuthorizationCodeGrant {
                code: SecretString::from("audit-code"),
                code_verifier: SecretString::from("audit-verifier"),
            })
            .await
            .expect("code exchange");
        let requests = server.received_requests().await.expect("requests");
        let refresh = &requests[requests.len() - 2];
        let exchange = &requests[requests.len() - 1];
        assert_eq!(
            refresh.headers["user-agent"],
            format!(
                "Codex Desktop/{core} (Mac OS {os_version}; arm64) unknown (Codex Desktop; {desktop})"
            )
        );
        assert_eq!(refresh.headers["originator"], "Codex Desktop");
        assert_eq!(refresh.headers["content-type"], "application/json");
        assert_eq!(
            exchange.headers["content-type"],
            "application/x-www-form-urlencoded"
        );
        for name in [
            "user-agent",
            "originator",
            "x-openai-internal-codex-residency",
            "x-openai-account-routing-override",
        ] {
            assert!(
                !exchange.headers.contains_key(name),
                "code exchange: {name}"
            );
        }
        for request in [refresh, exchange] {
            assert_eq!(request.headers["accept"], "*/*");
            for name in [
                "authorization",
                "chatgpt-account-id",
                "version",
                "cookie",
                "x-openai-fedramp",
            ] {
                assert!(!request.headers.contains_key(name), "auth request: {name}");
            }
        }
    }
    *policy.0.lock().unwrap() = gateway_core::account::OpaqueProviderData::new(Default::default());
    assert!(matches!(
        client.refresh("audit-refresh", RefreshReason::Forced).await,
        Err(RefreshFailure::RetryableTransport { .. })
    ));
    client
        .exchange_authorization_code(AuthorizationCodeGrant {
            code: SecretString::from("audit-code"),
            code_verifier: SecretString::from("audit-verifier"),
        })
        .await
        .expect("code exchange does not depend on the runtime profile");
    assert_eq!(server.received_requests().await.unwrap().len(), 5);
}

fn client(server: &MockServer) -> OpenAiTokenClient {
    OpenAiTokenClient::new(
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("test HTTP client"),
        TokenClientConfig {
            client_id: "test-public-client".to_owned(),
            token_endpoint: format!("{}/oauth/token", server.uri()),
        },
        provider_openai::profile::CodexWireProfileState::new(Default::default()),
        crate::support::runtime_policy(),
    )
}

#[tokio::test]
async fn oversized_chunked_oauth_response_should_fail_closed_and_redact_body() {
    let server = MockServer::start().await;
    let marker = "oauth-secret-response-marker";
    let body = format!(
        "{{\"error\":\"invalid_grant\",\"marker\":\"{marker}\",\"padding\":\"{}\"}}",
        "x".repeat(70 * 1024)
    );
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(
            ResponseTemplate::new(400)
                .insert_header("transfer-encoding", "chunked")
                .set_body_string(body),
        )
        .expect(1)
        .mount(&server)
        .await;

    let failure = client(&server)
        .refresh("refresh-secret-request-marker", RefreshReason::Forced)
        .await
        .expect_err("oversized response must fail closed before body classification");
    let diagnostic = format!("{failure:?} {failure}");

    assert!(matches!(
        failure,
        RefreshFailure::Transport { upstream: None, .. }
    ));
    assert!(!diagnostic.contains(marker));
    assert!(!diagnostic.contains("refresh-secret-request-marker"));
}

#[tokio::test]
async fn bounded_oauth_response_should_parse_the_official_rotated_token_fields() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "access-rotated",
            "refresh_token": "refresh-rotated",
            "id_token": "header.e30.signature",
            "expires_in": 3600
        })))
        .expect(1)
        .mount(&server)
        .await;

    let tokens = client(&server)
        .refresh("refresh-initial", RefreshReason::Forced)
        .await
        .expect("bounded response");

    assert_eq!(tokens.access_token.as_deref(), Some("access-rotated"));
    assert_eq!(tokens.refresh_token.as_deref(), Some("refresh-rotated"));
    assert_eq!(tokens.id_token.as_deref(), Some("header.e30.signature"));
}

#[tokio::test]
async fn refresh_response_should_reject_a_malformed_rotated_id_token() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "access-rotated",
            "id_token": "not-a-jwt"
        })))
        .expect(1)
        .mount(&server)
        .await;

    let failure = client(&server)
        .refresh("refresh-initial", RefreshReason::Forced)
        .await
        .expect_err("malformed ID token must not replace the stored token set");

    assert!(matches!(
        failure,
        RefreshFailure::Transport { upstream: None, .. }
    ));
}

#[tokio::test]
async fn refresh_response_should_allow_all_rotated_tokens_to_be_omitted() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .expect(1)
        .mount(&server)
        .await;

    let tokens = client(&server)
        .refresh("refresh-initial", RefreshReason::Forced)
        .await
        .expect("official refresh response fields are optional");

    assert!(tokens.access_token.is_none());
    assert!(tokens.refresh_token.is_none());
    assert!(tokens.id_token.is_none());
}

#[tokio::test]
async fn refresh_response_keeps_the_upstream_rotated_token_verbatim() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "access-rotated",
            "refresh_token": " ",
            "expires_in": 3600
        })))
        .expect(1)
        .mount(&server)
        .await;

    let tokens = client(&server)
        .refresh("refresh-initial", RefreshReason::Forced)
        .await
        .expect("upstream response is accepted");

    assert_eq!(tokens.refresh_token.as_deref(), Some(" "));
}

#[tokio::test]
async fn refresh_should_exchange_the_official_json_fields() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "new-access",
            "refresh_token": "new-refresh",
            "expires_in": 3600
        })))
        .expect(1)
        .mount(&server)
        .await;

    client(&server)
        .refresh("refresh secret", RefreshReason::Forced)
        .await
        .expect("refresh succeeds");
    let requests = server.received_requests().await.expect("received request");
    let body: serde_json::Value =
        serde_json::from_slice(&requests[0].body).expect("JSON request body");

    assert_eq!(
        body,
        serde_json::json!({
            "client_id": "test-public-client",
            "grant_type": "refresh_token",
            "refresh_token": "refresh secret",
            "refresh_reason": "forced"
        })
    );
    assert_eq!(
        requests[0]
            .headers
            .get("content-type")
            .and_then(|value| value.to_str().ok()),
        Some("application/json")
    );
}

#[tokio::test]
async fn authorization_code_exchange_should_require_bounded_oidc_token_set_and_pkce_form() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "header.access.signature",
            "refresh_token": "refresh-token",
            "id_token": "header.id.signature",
            "scope": "openid  email",
            "token_type": "Bearer",
            "expires_in": 3600
        })))
        .expect(1)
        .mount(&server)
        .await;

    let tokens = client(&server)
        .exchange_authorization_code(AuthorizationCodeGrant {
            code: SecretString::from("authorization code"),
            code_verifier: SecretString::from("pkce-verifier-secret"),
        })
        .await
        .expect("exchange bounded OIDC token set");
    let requests = server.received_requests().await.expect("received request");
    let body = String::from_utf8(requests[0].body.clone()).expect("form body");

    assert_eq!(
        tokens.secret.access_token.expose_secret(),
        "header.access.signature"
    );
    assert_eq!(tokens.id_token.expose_secret(), "header.id.signature");
    assert_eq!(tokens.scopes.unwrap(), ["openid", "email"]);
    assert!(body.contains("grant_type=authorization_code"));
    assert!(body.contains("client_id=test-public-client"));
    assert!(body.contains("code=authorization+code"));
    assert!(body.contains("code_verifier=pkce-verifier-secret"));
    assert!(body.contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A1455%2Fauth%2Fcallback"));
}

#[tokio::test]
async fn authorization_code_exchange_keeps_upstream_access_and_refresh_tokens_verbatim() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": " ",
            "refresh_token": "",
            "id_token": "header.payload.signature"
        })))
        .expect(1)
        .mount(&server)
        .await;

    let tokens = client(&server)
        .exchange_authorization_code(AuthorizationCodeGrant {
            code: SecretString::from("authorization-code"),
            code_verifier: SecretString::from("pkce-verifier"),
        })
        .await
        .expect("token endpoint response is trusted structurally");

    assert_eq!(tokens.secret.access_token.expose_secret(), " ");
    assert_eq!(
        tokens
            .secret
            .refresh_token
            .as_ref()
            .expect("required response field")
            .expose_secret(),
        ""
    );
}

#[tokio::test]
async fn authorization_code_response_timeouts_remain_ambiguous_without_exposing_request_material() {
    use std::error::Error as _;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    for partial_body in [false, true] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            let count = socket.read(&mut request).await.unwrap();
            assert!(request[..count].starts_with(b"POST "));
            if partial_body {
                socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n{\"access_token\":\"PRIVATE_BODY").await.unwrap();
            }
            std::future::pending::<()>().await;
        });
        let client = OpenAiTokenClient::new(
            reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_millis(250))
                .build()
                .unwrap(),
            TokenClientConfig {
                client_id: "test-public-client".to_owned(),
                token_endpoint: format!("http://{address}/oauth/token?PRIVATE_URL_MARKER"),
            },
            provider_openai::profile::CodexWireProfileState::new(Default::default()),
            crate::support::runtime_policy(),
        );
        let error = client
            .exchange_authorization_code(AuthorizationCodeGrant {
                code: SecretString::from("PRIVATE_CODE"),
                code_verifier: SecretString::from("PRIVATE_VERIFIER"),
            })
            .await
            .unwrap_err();
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
        assert!(matches!(
            error,
            AuthorizationCodeExchangeError::Ambiguous { .. }
        ));
        let mut source = error.source();
        let transport = loop {
            let cause = source.expect("transport cause must survive classification");
            if let Some(transport) = cause.downcast_ref::<reqwest::Error>() {
                break transport;
            }
            source = cause.source();
        };
        assert!(transport.is_timeout());
        assert!(!transport.is_connect());
        assert!(transport.url().is_none());
        assert!(!format!("{error:?} {error}").contains("PRIVATE_"));
        let details =
            gateway_core::error::ErrorDetails::capture(Some(&error.into()), None, true).unwrap();
        assert!(!details.as_str().contains("PRIVATE_"));
    }
}

#[tokio::test]
async fn authorization_code_exchange_requires_id_token_and_json_response() {
    let missing_id = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "header.access.signature",
            "refresh_token": "refresh-token",
            "token_type": "Bearer",
            "expires_in": 3600
        })))
        .mount(&missing_id)
        .await;
    let non_json = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(200).set_body_string("not-json"))
        .mount(&non_json)
        .await;

    for server in [&missing_id, &non_json] {
        let error = client(server)
            .exchange_authorization_code(AuthorizationCodeGrant {
                code: SecretString::from("code-secret"),
                code_verifier: SecretString::from("verifier-secret"),
            })
            .await
            .expect_err("invalid token response fails closed");
        assert!(matches!(error, AuthorizationCodeExchangeError::Rejected));
    }
}

#[tokio::test]
async fn refresh_token_reuse_should_be_classified_as_invalid_grant() {
    let upstream_message = "Your refresh token has already been used to generate a new access token. Please try signing in again.";
    let failure = refresh_failure(
        400,
        r#"{"error":{"message":"Your refresh token has already been used to generate a new access token. Please try signing in again.","type":"invalid_request_error","param":null,"code":"refresh_token_reused"}}"#,
    )
    .await;

    let RefreshFailure::InvalidGrant { message, upstream } = failure else {
        panic!("refresh-token reuse must be terminal");
    };
    assert_eq!(message.as_deref(), Some(upstream_message));
    let upstream = upstream.expect("complete upstream failure");
    assert_eq!(upstream.status(), 400);
    assert_eq!(upstream.code(), Some("refresh_token_reused"));
    assert_eq!(upstream.error_type(), Some("invalid_request_error"));
    assert!(upstream.body().contains(r#""code":"refresh_token_reused""#));
}

#[tokio::test]
async fn generic_invalid_grant_should_remain_transient() {
    let body = r#"{"error":"invalid_grant","error_description":"not the official refresh error message field"}"#;
    let failure = refresh_failure(400, body).await;
    let diagnostic = format!("{failure:?} {failure}");

    let RefreshFailure::Transport {
        message, upstream, ..
    } = failure
    else {
        panic!("generic invalid_grant must remain transient");
    };
    assert_eq!(message, None);
    let upstream = upstream.expect("complete upstream failure");
    assert_eq!(upstream.code(), Some("invalid_grant"));
    assert_eq!(upstream.body(), body);
    assert!(!diagnostic.contains("error_description"));
}

#[tokio::test]
async fn unauthorized_with_unknown_code_should_preserve_details_and_remain_retryable() {
    let body = r#"{
        "error": {
            "message": "Invalid refresh token.",
            "type": "invalid_request_error",
            "param": null,
            "code": "invalid_refresh_token"
        }
    }"#;
    let failure = refresh_failure(401, body).await;

    let RefreshFailure::Transport {
        message, upstream, ..
    } = failure
    else {
        panic!("a 401 without a terminal refresh code must remain retryable");
    };
    assert_eq!(message.as_deref(), Some("Invalid refresh token."));
    let upstream = upstream.expect("complete upstream failure");
    assert_eq!(upstream.status(), 401);
    assert_eq!(upstream.code(), Some("invalid_refresh_token"));
    assert_eq!(upstream.error_type(), Some("invalid_request_error"));
    assert_eq!(upstream.body(), body);
}

#[tokio::test]
async fn deactivated_account_should_be_classified_as_banned() {
    let failure = refresh_failure(
        403,
        r#"{"error":{"code":"access_denied","message":"account has been deactivated"}}"#,
    )
    .await;

    let RefreshFailure::Banned { message, upstream } = failure else {
        panic!("deactivated account must be banned");
    };
    assert_eq!(message.as_deref(), Some("account has been deactivated"));
    assert_eq!(upstream.expect("complete upstream failure").status(), 403);
}

#[tokio::test]
async fn unstructured_account_and_token_errors_remain_transient_refresh_failures() {
    for (status, body) in [
        (401, "Unauthorized"),
        (403, "account is banned"),
        (400, "account disabled"),
        (400, "quota exceeded"),
        (400, "token_revoked"),
    ] {
        let failure = refresh_failure(status, body).await;
        assert_transport_failure(&failure, status, None, body);
    }
}

#[tokio::test]
async fn recognized_refresh_codes_should_take_precedence_over_http_status() {
    let expired =
        r#"{"error":{"code":"refresh_token_expired","message":"Refresh token expired."}}"#;
    for (status, body) in [
        (401, expired),
        (401, r#"{"error":"refresh_token_reused"}"#),
        (401, r#"{"code":"refresh_token_invalidated"}"#),
        (429, expired),
        (500, expired),
        (502, expired),
        (503, expired),
    ] {
        let failure = refresh_failure(status, body).await;
        let RefreshFailure::InvalidGrant { upstream, .. } = failure else {
            panic!("explicit refresh-token rejection must be terminal for HTTP {status}");
        };
        let upstream = upstream.expect("complete upstream failure");
        assert_eq!(upstream.status(), status);
        assert_eq!(upstream.body(), body);
    }
}

#[tokio::test]
async fn unknown_server_error_or_rate_limit_should_remain_transient() {
    let body = r#"{"error":{"code":"temporarily_unavailable","message":"Try again."}}"#;
    for status in [500, 502, 503, 429] {
        let failure = refresh_failure(status, body).await;
        assert_transport_failure(&failure, status, Some("Try again."), body);
    }
}

fn assert_transport_failure(
    failure: &RefreshFailure,
    status: u16,
    message: Option<&str>,
    body: &str,
) {
    let RefreshFailure::Transport {
        message: actual_message,
        upstream,
        ..
    } = failure
    else {
        panic!("status {status} must classify as transient");
    };
    assert_eq!(actual_message.as_deref(), message);
    let upstream = upstream.as_deref().expect("complete upstream failure");
    assert_eq!(upstream.status(), status);
    assert_eq!(upstream.body(), body);
}

async fn refresh_failure(status: u16, body: &str) -> RefreshFailure {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(status).set_body_string(body))
        .expect(1)
        .mount(&server)
        .await;

    client(&server)
        .refresh("refresh-secret", RefreshReason::Forced)
        .await
        .expect_err("refresh must fail")
}

#[tokio::test]
async fn oauth_failure_retains_unknown_code_and_redacts_token_material() {
    let server = MockServer::start().await;
    Mock::given(method("POST")).and(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(503).set_body_json(serde_json::json!({
            "error": {"code":"FUTURE_OAUTH_FAILURE","message":"request PRIVATE_REFRESH_INPUT failed"},
            "access_token":"PRIVATE_ACCESS_OUTPUT", "nested":[{"id_token":"PRIVATE_ID_OUTPUT"}, {"refresh_token":"PRIVATE_SECOND_OUTPUT"}]
        }))).mount(&server).await;
    let error = client(&server)
        .refresh("PRIVATE_REFRESH_INPUT", RefreshReason::Forced)
        .await
        .unwrap_err();
    assert_eq!(error.classification(), "transport-ambiguous");
    let upstream = error.upstream().unwrap();
    assert_eq!(upstream.status(), 503);
    assert_eq!(upstream.code(), Some("FUTURE_OAUTH_FAILURE"));
    assert!(upstream.redacted());
    assert!(upstream.body().contains("FUTURE_OAUTH_FAILURE"));
    assert!(!upstream.body().contains("PRIVATE_"));
    assert!(!format!("{error:?} {error}").contains("FUTURE_OAUTH_FAILURE"));
}

#[tokio::test]
async fn malformed_success_retains_json_source_without_retaining_token_body() {
    use std::error::Error as _;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string("{\"access_token\":\"PRIVATE_ACCESS\", invalid"),
        )
        .mount(&server)
        .await;
    let error = client(&server)
        .refresh("refresh", RefreshReason::Forced)
        .await
        .unwrap_err();
    let source = error
        .source()
        .unwrap()
        .downcast_ref::<serde_json::Error>()
        .unwrap();
    assert!(source.column() > 0);
    assert!(error.upstream().is_none());
    assert!(!format!("{error:?} {error}").contains("PRIVATE_ACCESS"));
}
