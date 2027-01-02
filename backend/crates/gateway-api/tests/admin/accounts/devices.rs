//! 登录设备管理端鉴权、确认与参数边界验证

use super::super::AdminTestFixture;
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use serde_json::{Value, json};
use tower::ServiceExt as _;

#[tokio::test]
async fn device_mutations_require_admin_confirmation_and_hashed_targets() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let app = fixture.router();
    let base = json!({"accountId":"acct_devices","version":"a".repeat(64)});
    for (operation, authenticated, expected) in [
        (
            json!({"scope":"all","confirmed":true}),
            false,
            StatusCode::UNAUTHORIZED,
        ),
        (
            json!({"scope":"all","confirmed":false}),
            true,
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            json!({"scope":"all"}),
            true,
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            json!({"scope":"one","deviceId":"upstream-session-id"}),
            true,
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            json!({"scope":"all","confirmed":true,"unknownField":true}),
            true,
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            json!({"scope":"others"}),
            true,
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        let mut body = base.clone();
        body.as_object_mut()
            .unwrap()
            .extend(operation.as_object().unwrap().clone());
        let path = "/api/admin/accounts/devices/sign-out";
        #[cfg(feature = "openapi")]
        if expected == StatusCode::UNPROCESSABLE_ENTITY {
            crate::support::openapi::assert_invalid_post(path, &body);
        }
        let mut request = Request::builder()
            .method("POST")
            .uri(path)
            .header("x-request-id", "req_devices")
            .header(header::CONTENT_TYPE, "application/json");
        if authenticated {
            request = request.header(header::COOKIE, "cpr_session=valid-session");
        }
        let response = app
            .clone()
            .oneshot(request.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), expected, "operation={operation}");
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
        let payload: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(payload["status"], expected.as_u16());
        assert!(!String::from_utf8_lossy(&bytes).contains("upstream-session-id"));
    }
}
