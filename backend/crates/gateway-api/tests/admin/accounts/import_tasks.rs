//! 验证账号导入任务接口的幂等、恢复、停止与输入保护

use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use serde_json::{Value, json};
use tower::ServiceExt as _;

use super::super::AdminTestFixture;

async fn send(
    fixture: &AdminTestFixture,
    method: &str,
    uri: &str,
    body: Value,
    authenticated: bool,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("x-request-id", "import-task-contract");
    if authenticated {
        request = request.header(header::COOKIE, "cpr_session=valid-session");
    }
    let body = if method == "GET" {
        assert!(body.is_null());
        Body::empty()
    } else {
        request = request.header(header::CONTENT_TYPE, "application/json");
        Body::from(body.to_string())
    };
    let response = fixture
        .router()
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap();
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let status = response.status();
    let content_type = if status.is_success() {
        "application/json"
    } else {
        "application/problem+json"
    };
    assert_eq!(response.headers()[header::CONTENT_TYPE], content_type);
    let bytes = to_bytes(response.into_body(), 8 * 1024 * 1024)
        .await
        .unwrap();
    let value: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(!value.to_string().contains("synthetic-sensitive-token"));
    (status, value)
}

fn input() -> Value {
    json!({"submissionId": "01994fcb-a333-7333-8000-000000000001", "items": [{"provider": "openai", "data": {"refreshToken": "synthetic-sensitive-token"}}]})
}

#[tokio::test]
async fn import_tasks_should_accept_list_restore_stop_and_deduplicate_without_echoing_credentials()
{
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let (status, accepted) = send(
        &fixture,
        "POST",
        "/api/admin/accounts/import-tasks",
        input(),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let id = accepted["taskId"].as_str().unwrap();
    let (_, retried) = send(
        &fixture,
        "POST",
        "/api/admin/accounts/import-tasks",
        input(),
        true,
    )
    .await;
    assert_eq!(retried["taskId"], id);
    let (_, list) = send(
        &fixture,
        "GET",
        "/api/admin/accounts/import-tasks",
        Value::Null,
        true,
    )
    .await;
    assert_eq!(list["items"].as_array().unwrap().len(), 1);
    let (_, detail) = send(
        &fixture,
        "GET",
        &format!("/api/admin/accounts/import-tasks/detail?taskId={id}"),
        Value::Null,
        true,
    )
    .await;
    assert_eq!(detail["items"][0]["status"], "pending");
    let (_, stopped) = send(
        &fixture,
        "POST",
        "/api/admin/accounts/import-tasks/stop",
        json!({"taskId": id}),
        true,
    )
    .await;
    assert_eq!(stopped["counts"]["skipped"], 1);
    assert!(stopped["finishedAt"].is_string());
    let mut changed = input();
    changed["items"][0]["data"]["refreshToken"] = json!("changed-synthetic-input");
    assert_eq!(
        send(
            &fixture,
            "POST",
            "/api/admin/accounts/import-tasks",
            changed,
            true
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
}

#[tokio::test]
async fn import_tasks_should_require_admin_and_enforce_input_bounds() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    for (method, uri, body) in [
        ("POST", "/api/admin/accounts/import-tasks", input()),
        ("GET", "/api/admin/accounts/import-tasks", Value::Null),
        (
            "GET",
            "/api/admin/accounts/import-tasks/detail?taskId=01994fcb-a333-7333-8000-000000000001",
            Value::Null,
        ),
        (
            "POST",
            "/api/admin/accounts/import-tasks/stop",
            json!({"taskId": "01994fcb-a333-7333-8000-000000000001"}),
        ),
    ] {
        assert_eq!(
            send(&fixture, method, uri, body, false).await.0,
            StatusCode::UNAUTHORIZED
        );
    }
    for (count, problem_type) in [
        (0, "/problems/account/import-empty"),
        (201, "/problems/account/import-limit-exceeded"),
    ] {
        let mut body = input();
        body["items"] = json!(vec![body["items"][0].clone(); count]);
        let (status, problem) = send(
            &fixture,
            "POST",
            "/api/admin/accounts/import-tasks",
            body,
            true,
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(problem["status"], status.as_u16());
        assert_eq!(problem["type"], problem_type);
        if count > 0 {
            assert_eq!(problem["params"], json!({"limit": 200}));
        }
    }
    let mut body = input();
    body["items"][0]["data"]["refreshToken"] = json!("x".repeat(4 * 1024 * 1024));
    assert_eq!(
        send(
            &fixture,
            "POST",
            "/api/admin/accounts/import-tasks",
            body,
            true
        )
        .await
        .0,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    let (status, list) = send(
        &fixture,
        "GET",
        "/api/admin/accounts/import-tasks",
        Value::Null,
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list["items"], json!([]));
}
