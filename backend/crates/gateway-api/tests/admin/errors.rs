//! 验证管理接口的 Problem Details、状态码与输入信息脱敏

use crate::support::{json_request, response_json};
use axum::{
    Router,
    body::Body,
    http::{Method, Request, StatusCode, header},
};
use gateway_api::SessionState;
use serde_json::{Value, json};
use tower::ServiceExt as _;

use super::{AdminTestFixture, AdminTestState};

const SESSION_COOKIE: &str = "cpr_session=valid-session";

fn app(state: AdminTestState) -> Router {
    crate::data_plane::api_router_with_admin(state.admin_services().clone()).layer(axum::Extension(
        axum::extract::ConnectInfo(std::net::SocketAddr::from(([127, 0, 0, 1], 41000))),
    ))
}

fn request(method: Method, uri: &str, body: Body) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("x-request-id", "req_admin_errors")
        .body(body)
        .expect("build admin error request")
}

async fn assert_problem(
    response: axum::response::Response,
    status: StatusCode,
    problem_type: &str,
) -> Value {
    assert_eq!(response.status(), status);
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "application/problem+json"
    );
    let problem = response_json(response).await;
    assert_eq!(problem["status"], status.as_u16());
    assert_eq!(problem["type"], problem_type);
    assert!(
        problem["title"]
            .as_str()
            .is_some_and(|title| !title.trim().is_empty())
    );
    for legacy_field in ["code", "message", "data"] {
        assert!(problem.get(legacy_field).is_none());
    }
    problem
}

#[tokio::test]
async fn malformed_login_json_returns_a_problem() {
    let fixture = AdminTestFixture::new().await;
    let mut request = request(
        Method::POST,
        "/api/auth/login",
        Body::from(r#"{"password":"secret""#),
    );
    request
        .headers_mut()
        .insert(header::CONTENT_TYPE, "application/json".parse().unwrap());

    let response = app(fixture.state())
        .oneshot(request)
        .await
        .expect("malformed JSON response");
    assert_problem(
        response,
        StatusCode::BAD_REQUEST,
        "/problems/common/malformed-json",
    )
    .await;
}

#[tokio::test]
async fn invalid_login_json_data_should_not_echo_the_submitted_value() {
    let fixture = AdminTestFixture::new().await;
    let submitted = "password-must-not-leak";
    let mut request = request(
        Method::POST,
        "/api/auth/login",
        Body::from(
            json!({ "mode": "admin", "password": submitted, "rememberMe": true }).to_string(),
        ),
    );
    request
        .headers_mut()
        .insert(header::CONTENT_TYPE, "application/json".parse().unwrap());

    let response = app(fixture.state())
        .oneshot(request)
        .await
        .expect("invalid JSON data response");
    let problem = assert_problem(
        response,
        StatusCode::UNPROCESSABLE_ENTITY,
        "/problems/common/invalid-body",
    )
    .await;
    assert!(!problem.to_string().contains(submitted));
}

#[tokio::test]
async fn login_requires_json_content_type() {
    let fixture = AdminTestFixture::new().await;
    let response = app(fixture.state())
        .oneshot(request(
            Method::POST,
            "/api/auth/login",
            Body::from(json!({ "mode": "admin", "password": "secret" }).to_string()),
        ))
        .await
        .expect("missing JSON content type response");
    assert_problem(
        response,
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        "/problems/common/json-required",
    )
    .await;
}

#[tokio::test]
async fn malformed_admin_query_returns_an_invalid_query_problem() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let mut request = request(
        Method::GET,
        "/api/admin/usage/records?page=not-a-number",
        Body::empty(),
    );
    request
        .headers_mut()
        .insert(header::COOKIE, SESSION_COOKIE.parse().unwrap());

    let response = app(fixture.state())
        .oneshot(request)
        .await
        .expect("invalid query response");
    assert_problem(
        response,
        StatusCode::BAD_REQUEST,
        "/problems/common/invalid-query",
    )
    .await;
}

#[tokio::test]
async fn client_key_mutations_reject_confusion_between_single_and_batch_ids() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let router = app(fixture.state());
    for (action, payload) in [
        ("enable", json!({"id": ["key_1"]})),
        ("disable", json!({"id": ["key_1"]})),
        ("batch-update", json!({"ids": "key_1", "enabled": false})),
        ("delete", json!("key_1")),
    ] {
        let path = format!("/api/admin/client-keys/{action}");
        #[cfg(feature = "openapi")]
        crate::support::openapi::assert_invalid_post(&path, &payload);
        let mut request = json_request(Method::POST, &path, payload);
        request
            .headers_mut()
            .insert(header::COOKIE, SESSION_COOKIE.parse().unwrap());
        let response = router.clone().oneshot(request).await.unwrap();
        assert_problem(
            response,
            StatusCode::UNPROCESSABLE_ENTITY,
            "/problems/common/invalid-body",
        )
        .await;
    }
}

#[tokio::test]
async fn client_key_validation_reports_all_invalid_fields_without_echoing_values() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let router = app(fixture.state());
    let secret = "private-key-must-not-leak\n";
    for action in ["create", "update"] {
        let mut payload = json!({
            "name": " ",
            "groupIds": [],
            "maxConcurrency": u64::MAX,
            "requestsPerMinute": 0,
            "dailyLimitUsd": "-1",
            "weeklyLimitUsd": "0.00000000001",
        });
        let mut expected = vec![
            ("/name", "/problems/validation/required"),
            ("/maxConcurrency", "/problems/validation/invalid"),
            ("/dailyLimitUsd", "/problems/validation/invalid"),
            ("/weeklyLimitUsd", "/problems/validation/invalid"),
        ];
        if action == "update" {
            payload["id"] = json!("key_existing");
        } else {
            payload["customKey"] = json!(secret);
            expected.push(("/customKey", "/problems/validation/invalid"));
        }
        let path = format!("/api/admin/client-keys/{action}");
        let mut request = json_request(Method::POST, &path, payload);
        request
            .headers_mut()
            .insert(header::COOKIE, SESSION_COOKIE.parse().unwrap());
        let response = router.clone().oneshot(request).await.unwrap();
        let problem = assert_problem(
            response,
            StatusCode::UNPROCESSABLE_ENTITY,
            "/problems/validation",
        )
        .await;
        assert!(!problem.to_string().contains(secret.trim()));
        let errors = problem["errors"].as_array().unwrap();
        assert_eq!(errors.len(), expected.len(), "{action}");
        for (pointer, rule) in expected {
            assert!(
                errors.contains(&json!({"pointer": pointer, "type": rule})),
                "{action}: {pointer}"
            );
        }
    }
}

#[tokio::test]
async fn invalid_time_range_returns_a_specific_problem() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let mut request = request(
        Method::GET,
        "/api/admin/dashboard/summary?startTime=not-a-time",
        Body::empty(),
    );
    request
        .headers_mut()
        .insert(header::COOKIE, SESSION_COOKIE.parse().unwrap());

    let response = app(fixture.state())
        .oneshot(request)
        .await
        .expect("invalid time range response");
    assert_problem(
        response,
        StatusCode::BAD_REQUEST,
        "/problems/common/invalid-time-range",
    )
    .await;
}

#[tokio::test]
async fn unknown_admin_path_should_not_fall_through_to_the_spa() {
    let fixture = AdminTestFixture::new().await;
    let response = app(fixture.state())
        .oneshot(request(
            Method::GET,
            "/api/admin/not-a-real-route",
            Body::empty(),
        ))
        .await
        .expect("unknown admin path response");
    assert_problem(
        response,
        StatusCode::NOT_FOUND,
        "/problems/common/route-not-found",
    )
    .await;
}

#[tokio::test]
async fn unsupported_admin_method_preserves_the_allow_header() {
    let fixture = AdminTestFixture::new().await;
    let response = app(fixture.state())
        .oneshot(request(Method::POST, "/api/auth/status", Body::empty()))
        .await
        .expect("unsupported admin method response");
    assert_eq!(response.headers()[header::ALLOW], "GET,HEAD");
    assert_problem(
        response,
        StatusCode::METHOD_NOT_ALLOWED,
        "/problems/common/method-not-allowed",
    )
    .await;
}

#[cfg(feature = "openapi")]
#[tokio::test]
async fn protected_openapi_operations_should_reject_anonymous_requests() {
    use crate::support::openapi::API;

    let router = app(AdminTestFixture::new().await.state());
    let parameter = regex::Regex::new(r"\{[^}]+\}").unwrap();
    for (path, item) in API["paths"].as_object().unwrap() {
        for (method, op) in item.as_object().unwrap() {
            let security = op
                .get("security")
                .unwrap_or(&API["security"])
                .as_array()
                .unwrap();
            let public = security.is_empty()
                || security
                    .iter()
                    .any(|scheme| scheme.as_object().is_some_and(serde_json::Map::is_empty));
            if public {
                assert!(
                    !path.starts_with("/api/admin/") && !path.starts_with("/api/key-usage/"),
                    "{method} {path} 不应允许匿名访问"
                );
                continue;
            }
            let method = Method::from_bytes(method.to_ascii_uppercase().as_bytes()).unwrap();
            let uri = parameter.replace_all(path, "1");
            let request = if path == "/api/auth/password" {
                // 密码变更先解析 JSON 再检查会话，需发送结构有效的请求
                json_request(
                    method,
                    &uri,
                    json!({"currentPassword":"current-example", "newPassword":"another-example"}),
                )
            } else {
                request(method, &uri, Body::empty())
            };
            let response = router.clone().oneshot(request).await.unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{} {path}",
                op["operationId"]
            );
            assert_eq!(
                response.headers()[header::WWW_AUTHENTICATE],
                r#"CPR realm="cpr""#
            );
        }
    }
}

#[tokio::test]
async fn admin_auth_problems_distinguish_session_login_and_api_key_failures() {
    let fixture = AdminTestFixture::new().await;
    let unauthenticated = app(fixture.state())
        .clone()
        .oneshot(request(Method::GET, "/api/admin/accounts", Body::empty()))
        .await
        .expect("missing session response");
    let mut invalid_api_key = request(Method::GET, "/api/admin/accounts", Body::empty());
    invalid_api_key
        .headers_mut()
        .insert("x-api-key", "admin-invalid".parse().unwrap());
    let invalid_api_key = app(fixture.state())
        .clone()
        .oneshot(invalid_api_key)
        .await
        .expect("invalid API key response");
    let mut invalid_login = request(
        Method::POST,
        "/api/auth/login",
        Body::from(json!({ "mode": "admin", "password": "wrong-password" }).to_string()),
    );
    invalid_login
        .headers_mut()
        .insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
    let invalid_login = app(fixture.state())
        .oneshot(invalid_login)
        .await
        .expect("invalid credentials response");

    for (response, problem_type) in [
        (unauthenticated, "/problems/auth/session-required"),
        (invalid_login, "/problems/auth/invalid-credentials"),
        (invalid_api_key, "/problems/auth/invalid-api-key"),
    ] {
        assert_eq!(
            response.headers()[header::WWW_AUTHENTICATE],
            r#"CPR realm="cpr""#
        );
        assert_problem(response, StatusCode::UNAUTHORIZED, problem_type).await;
    }
}

const CONSOLE_ORIGIN: &str = "https://console.example";

async fn cors_app(request_id_header: &str) -> Router {
    let fixture = AdminTestFixture::new().await;
    crate::data_plane::api_router_with_config(
        fixture.services,
        gateway_api::ApiConfig {
            asset_directory: std::env::temp_dir(),
            cors_allowed_origins: vec![CONSOLE_ORIGIN.into()],
            request_timeout_seconds: None,
            request_id_header: request_id_header.into(),
        },
    )
}

#[tokio::test]
async fn cors_exposes_control_plane_headers_and_preserves_the_configured_request_id() {
    for request_id_header in ["x-request-id", "x-trace-id"] {
        let router = cors_app(request_id_header).await;
        for (path, status) in [
            ("/api/admin/accounts", StatusCode::UNAUTHORIZED),
            ("/api/auth/status", StatusCode::OK),
            ("/api/key-usage/overview", StatusCode::UNAUTHORIZED),
        ] {
            let mut req = request(Method::GET, path, Body::empty());
            req.headers_mut()
                .insert(header::ORIGIN, CONSOLE_ORIGIN.parse().unwrap());
            req.headers_mut()
                .insert(request_id_header, "tracked".parse().unwrap());
            let response = router.clone().oneshot(req).await.unwrap();
            let headers = response.headers();
            assert_eq!(response.status(), status);
            assert_eq!(headers[header::ACCESS_CONTROL_ALLOW_ORIGIN], CONSOLE_ORIGIN);
            assert_eq!(headers[header::ACCESS_CONTROL_ALLOW_CREDENTIALS], "true");
            assert_eq!(headers[request_id_header], "tracked");
            assert_eq!(headers["x-request-id"], "tracked");
            let exposed = headers[header::ACCESS_CONTROL_EXPOSE_HEADERS]
                .to_str()
                .unwrap();
            for name in [
                request_id_header,
                "x-request-id",
                "retry-after",
                "www-authenticate",
            ] {
                assert!(
                    exposed
                        .split(',')
                        .any(|key| key.trim().eq_ignore_ascii_case(name)),
                    "{path}: {name}"
                );
            }
            assert_eq!(
                headers.contains_key(header::WWW_AUTHENTICATE),
                status == StatusCode::UNAUTHORIZED
            );
        }
    }
}

#[tokio::test]
async fn control_plane_headers_do_not_expand_cors_origins_or_change_model_authentication() {
    let router = cors_app("x-trace-id").await;
    let get = async |path: &str, origin: &str| {
        let req = Request::get(path)
            .header(header::ORIGIN, origin)
            .body(Body::empty())
            .unwrap();
        router.clone().oneshot(req).await.unwrap()
    };
    let denied = get("/api/admin/accounts", "https://other.example").await;
    assert!(
        !denied
            .headers()
            .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
    );

    let model = get("/v1/models", CONSOLE_ORIGIN).await;
    assert_eq!(model.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        model.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
        CONSOLE_ORIGIN
    );
    assert!(
        !model
            .headers()
            .contains_key(header::ACCESS_CONTROL_EXPOSE_HEADERS)
    );
    assert!(!model.headers().contains_key(header::WWW_AUTHENTICATE));
    assert!(!model.headers().contains_key("x-request-id"));
}

mod provider {
    use std::time::SystemTime;

    use chrono::Utc;
    use gateway_admin::{
        model::{
            Revision,
            accounts::{AccountPageItem, AccountRecord},
            problem::ProviderError,
        },
        ports::provider::{ProviderAdminError, ProviderAdminErrorKind as Kind},
    };
    use gateway_core::{
        account::{
            AccountStatusFacts, AccountWeight, CredentialState, QuotaState, resolve_account_status,
        },
        routing::ProviderKind,
    };
    use tower_http::request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer};

    use super::*;

    #[tokio::test]
    async fn unsupported_quota_should_preserve_account_capacity_wire() {
        let fixture = AdminTestFixture::new().await;
        fixture.auth.insert_session("valid-session");
        for (used_slots, total_slots) in [(Some(3), Some(5)), (Some(0), None), (None, Some(10))] {
            let mut stored = account("openai");
            stored.capacity = gateway_admin::model::accounts::AccountCapacity {
                used_slots,
                total_slots,
            };
            *fixture.account.lock().unwrap() = Some(stored);
            let mut request = request(
                Method::GET,
                "/api/admin/accounts/quota?accountId=acct_error_test",
                Body::empty(),
            );
            request
                .headers_mut()
                .insert(header::COOKIE, SESSION_COOKIE.parse().unwrap());
            let response = app(fixture.state()).oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = response_json(response).await;
            assert_eq!(
                body["account"]["capacity"],
                json!({
                    "usedSlots": used_slots,
                    "totalSlots": total_slots,
                })
            );
        }
    }

    #[tokio::test]
    async fn provider_public_errors_survive_import_credential_and_quota_refresh_handlers() {
        let fixture = AdminTestFixture::new().await;
        fixture.auth.insert_session("valid-session");
        for provider in ["openai", "xai"] {
            *fixture.account.lock().unwrap() = Some(account(provider));
            for (problem, status, problem_type) in [
                (
                    ProviderError::RefreshTokenReused,
                    StatusCode::BAD_REQUEST,
                    "/problems/provider/refresh-token-reused",
                ),
                (
                    ProviderError::RefreshBusy,
                    StatusCode::CONFLICT,
                    "/problems/provider/refresh-busy",
                ),
                (
                    ProviderError::InvalidPatProfile,
                    StatusCode::BAD_GATEWAY,
                    "/problems/provider/invalid-pat-profile",
                ),
                (
                    ProviderError::PatUnavailable,
                    StatusCode::SERVICE_UNAVAILABLE,
                    "/problems/provider/pat-unavailable",
                ),
                (
                    ProviderError::RefreshUnknown,
                    StatusCode::BAD_GATEWAY,
                    "/problems/provider/refresh-unknown",
                ),
            ] {
                let unknown = matches!(problem, ProviderError::RefreshUnknown);
                *fixture.provider_error.lock().unwrap() = Some(
                    ProviderAdminError::from(problem).with_message("raw-upstream-secret-marker"),
                );
                for (path, body) in [
                    (
                        "/api/admin/accounts/refresh",
                        json!({"accountId": "acct_error_test"}),
                    ),
                    (
                        "/api/admin/accounts/import",
                        json!({"provider": provider, "data": {"accessToken": "at-synthetic-test"}}),
                    ),
                    (
                        "/api/admin/accounts/quota/refresh",
                        json!({"accountId": "acct_error_test"}),
                    ),
                ] {
                    let response = send(&fixture, path, body).await;
                    assert_eq!(response.headers()["x-request-id"], "req_admin_errors");
                    let actual = assert_problem(response, status, problem_type).await;
                    assert_eq!(
                        actual.get("outcome").and_then(Value::as_str),
                        unknown.then_some("unknown")
                    );
                    assert!(!actual.to_string().contains("raw-upstream-secret-marker"));
                    assert_eq!(fixture.auth.audit_count(), 0);
                }
            }
        }
    }

    #[tokio::test]
    async fn provider_diagnostics_cannot_override_safe_fallbacks() {
        let fixture = AdminTestFixture::new().await;
        fixture.auth.insert_session("valid-session");
        for (kind, status, problem_type) in [
            (
                Kind::Invalid,
                StatusCode::BAD_REQUEST,
                "/problems/provider/invalid-request",
            ),
            (
                Kind::Unsupported,
                StatusCode::BAD_REQUEST,
                "/problems/provider/unsupported",
            ),
            (
                Kind::BadGateway,
                StatusCode::BAD_GATEWAY,
                "/problems/common/upstream-failure",
            ),
            (
                Kind::Unavailable,
                StatusCode::SERVICE_UNAVAILABLE,
                "/problems/provider/unavailable",
            ),
            (
                Kind::CredentialRefreshRequired,
                StatusCode::SERVICE_UNAVAILABLE,
                "/problems/provider/credential-refresh-required",
            ),
            (
                Kind::Ambiguous,
                StatusCode::BAD_GATEWAY,
                "/problems/common/upstream-result-unknown",
            ),
            (
                Kind::Internal,
                StatusCode::INTERNAL_SERVER_ERROR,
                "/problems/common/internal",
            ),
        ] {
            let error = ProviderAdminError::new(kind).with_message("private-provider-diagnostics");
            // 上游误标了可重试错误时，内部异常仍需脱敏，未确认结果也必须保留。
            *fixture.provider_error.lock().unwrap() =
                Some(if matches!(kind, Kind::Internal | Kind::Ambiguous) {
                    error.with_problem(ProviderError::RefreshBusy)
                } else {
                    error
                });
            let response = send(
                &fixture,
                "/api/admin/accounts/import",
                json!({"provider": "openai", "data": {}}),
            )
            .await;
            let body = assert_problem(response, status, problem_type).await;
            assert_eq!(
                body.get("outcome").and_then(Value::as_str),
                (kind == Kind::Ambiguous).then_some("unknown")
            );
            assert!(!body.to_string().contains("private-provider-diagnostics"));
        }
    }

    async fn send(fixture: &AdminTestFixture, path: &str, body: Value) -> axum::response::Response {
        let mut request = request(Method::POST, path, Body::from(body.to_string()));
        request
            .headers_mut()
            .insert(header::COOKIE, SESSION_COOKIE.parse().unwrap());
        request
            .headers_mut()
            .insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
        let name = header::HeaderName::from_static("x-request-id");
        app(fixture.state())
            .layer(PropagateRequestIdLayer::new(name.clone()))
            .layer(SetRequestIdLayer::new(name, MakeRequestUuid))
            .oneshot(request)
            .await
            .unwrap()
    }

    fn account(provider: &str) -> AccountPageItem {
        let now = Utc::now();
        let facts = AccountStatusFacts {
            quota_paused: false,
            enabled: true,
            credential_state: CredentialState::Ready,
            access_token_expires_at: None,
            quota: QuotaState::unknown(),
            cooldown: None,
            last_error_reason: None,
            last_error_message: None,
        };
        AccountPageItem {
            model_cooldowns: Vec::new(),
            outbound_proxy_summary: None,
            platform_icon: None,
            protection_rules: Vec::new(),
            capacity: gateway_admin::model::accounts::AccountCapacity {
                used_slots: None,
                total_slots: None,
            },
            account: AccountRecord {
                quota_paused: false,
                quota_settings: Default::default(),
                auto_use_quota_credits: false,
                outbound_proxy_id: None,
                outbound_proxy_enabled: true,
                outbound_proxy_blocked: false,
                notes: None,
                model_access: Default::default(),
                id: "acct_error_test".to_owned(),
                provider_kind: ProviderKind::new(provider).unwrap(),
                groups: Vec::new(),
                name: "synthetic account".to_owned(),
                email: None,
                upstream_user_id: None,
                upstream_account_id: None,
                plan_type: None,
                authentication_kind: "oauth".to_owned(),
                credential_revision: Revision::new(1).unwrap(),
                has_refresh_token: true,
                access_token_expires_at: None,
                next_refresh_at: None,
                enabled: facts.enabled,
                concurrency_limit: None,
                rpm_limit: None,
                weight: AccountWeight::default(),
                outbound_proxy: None,
                credential_state: facts.credential_state,
                credential_observed_at: now,
                quota: facts.quota,
                last_error_reason: None,
                last_error_message: None,
                created_at: now,
                updated_at: now,
            },
            projection: resolve_account_status(&facts, SystemTime::now()),
        }
    }
}
