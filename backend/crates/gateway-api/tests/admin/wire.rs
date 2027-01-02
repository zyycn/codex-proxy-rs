//! 管理资源、结构化错误和内部诊断的 HTTP 边界

use axum::{
    body::to_bytes,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use gateway_admin::model::{
    AdminError as ServiceError,
    problem::{AccountError, AuthError, CommonError, FieldViolation},
};
use gateway_api::admin::{AdminError, AdminPageData, AdminResponse, PageMeta};
use serde_json::{Value, json};

async fn response_json(response: Response) -> Value {
    let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
    serde_json::from_slice(&body).unwrap()
}

#[tokio::test]
async fn page_should_be_the_response_resource() {
    let page = AdminPageData::new(
        vec![json!({ "id": "resource_1" })],
        PageMeta::new(2, 10, 21, 3),
    );
    let response = AdminResponse::new(StatusCode::OK, page).into_response();
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
    assert_eq!(
        response_json(response).await,
        json!({
            "items": [{ "id": "resource_1" }],
            "page": { "page": 2, "pageSize": 10, "total": 21, "totalPages": 3 }
        })
    );
}

#[tokio::test]
async fn errors_should_identify_the_problem_and_match_the_http_status() {
    let cases: [(AdminError, u16, &str); 8] = [
        (
            AuthError::SessionRequired.into(),
            401,
            "auth/session-required",
        ),
        (
            AuthError::InvalidCredentials.into(),
            401,
            "auth/invalid-credentials",
        ),
        (AuthError::InvalidApiKey.into(), 401, "auth/invalid-api-key"),
        (AuthError::Forbidden.into(), 403, "auth/forbidden"),
        (AccountError::NotFound.into(), 404, "account/not-found"),
        (
            AccountError::ResetCreditBusy.into(),
            409,
            "account/reset-credit-busy",
        ),
        (
            CommonError::UpstreamFailure.into(),
            502,
            "common/upstream-failure",
        ),
        (
            CommonError::ServiceUnavailable.into(),
            503,
            "common/service-unavailable",
        ),
    ];
    for (error, status, path) in cases {
        let response = error.into_response();
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "application/problem+json"
        );
        assert_eq!(response.status(), status);
        let body = response_json(response).await;
        assert_eq!(body["type"], format!("/problems/{path}"));
        assert_eq!(body["status"], status);
        assert!(
            body["title"]
                .as_str()
                .is_some_and(|value| !value.is_empty())
        );
    }
}

#[tokio::test]
async fn errors_should_keep_parameters_separate_from_field_paths() {
    let error = AdminError::from(AccountError::ImportLimitExceeded { limit: 200 });
    assert_eq!(
        response_json(error.into_response()).await,
        json!({
            "type": "/problems/account/import-limit-exceeded",
            "status": 422,
            "title": "Account import limit exceeded",
            "params": {"limit": 200}
        })
    );
    let response = AdminError::validation(vec![
        FieldViolation::required("name"),
        FieldViolation::range("limits.a/b~c", 1, 100),
    ])
    .into_response();
    assert_eq!(response.status(), 422);
    assert_eq!(
        response_json(response).await["errors"],
        json!([
            {"type":"/problems/validation/required","pointer":"/name"},
            {"type":"/problems/validation/out-of-range","pointer":"/limits/a~1b~0c","params":{"min":1,"max":100}}
        ])
    );
}

#[tokio::test]
async fn internal_diagnostics_should_never_be_part_of_the_problem() {
    let service = ServiceError::internal("private diagnostic")
        .with_source(std::io::Error::other("private source"));
    let response = AdminError::from(service).into_response();
    assert!(
        response
            .extensions()
            .get::<ServiceError>()
            .unwrap()
            .error_details()
            .is_some()
    );
    assert_eq!(
        response_json(response).await,
        json!({
            "type": "/problems/common/internal", "title": "Internal server error", "status": 500
        })
    );
}

#[tokio::test]
async fn retry_and_uncertain_outcomes_should_remain_machine_readable() {
    let generic = AdminError::from(CommonError::RateLimited).into_response();
    assert_eq!(generic.status(), 429);
    assert!(generic.headers().get(header::RETRY_AFTER).is_none());
    assert_eq!(
        response_json(generic).await["type"],
        "/problems/common/rate-limited"
    );
    let login = AdminError::from(AuthError::LoginRateLimited { seconds: 17 }).into_response();
    assert_eq!(login.status(), 429);
    assert_eq!(login.headers()[header::RETRY_AFTER], "17");
    assert_eq!(
        response_json(login).await["type"],
        "/problems/auth/login-rate-limited"
    );
    let unknown = AdminError::from(CommonError::UpstreamResultUnknown).into_response();
    assert_eq!(unknown.status(), 502);
    assert_eq!(response_json(unknown).await["outcome"], "unknown");
}
