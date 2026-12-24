//! 媒体路由与下游无状态 MCP 控制消息

use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use gateway_core::operation::Operation;
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::data_plane::{api_router, models::ModelsExecution};

const MCP: &str = "/v1/openai/backend-api/ps/mcp";

#[tokio::test]
async fn video_requests_keep_client_identity_for_provider_selection_without_credentials() {
    use super::live::{LIVE_KEY, LiveCapture};
    let capture = LiveCapture::new();
    let router = api_router(capture.clone()).await;
    for (path, body) in [
        (
            "/v1/openai/backend-api/files",
            json!({"file_name":"clip.mp4","file_size":42,"use_case":"codex"}),
        ),
        ("/v1/openai/backend-api/files/file_demo/uploaded", json!({})),
        (
            MCP,
            json!({"jsonrpc":"2.0","id":"init","method":"initialize","params":{
                "protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"client","version":"1"}
            }}),
        ),
        (MCP, json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})),
        (
            MCP,
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{
                "name":"sound.generate_audio","arguments":{"caption":{"description":"rain"},"seconds":1},"extension":true
            }}),
        ),
        (
            MCP,
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"video_understanding.video_view","arguments":{"source_ref":"sediment://file_demo"}}}),
        ),
    ] {
        let request = Request::post(path)
            .header("authorization", format!("Bearer {LIVE_KEY}"))
            .header("cookie", "local=1")
            .header("chatgpt-account-id", "other")
            .header("user-agent", "client/1")
            .header("originator", "client")
            .header("version", "1.2.3")
            .header("x-client-extension", "keep")
            .body(Body::from(body.to_string()))
            .unwrap();
        router.clone().oneshot(request).await.unwrap();
        let (Operation::ProviderHttp(http), _) = capture.operation().unwrap() else {
            panic!("expected provider endpoint");
        };
        if path == MCP {
            assert_eq!(http.endpoint(), "video-mcp");
            assert_eq!(
                serde_json::from_slice::<Value>(http.payload().body()).unwrap(),
                body
            );
        }
        let headers = http.payload().context()["opaque_request_headers"]
            .as_array()
            .unwrap();
        for (name, value) in [
            ("user-agent", "client/1"),
            ("originator", "client"),
            ("version", "1.2.3"),
            ("x-client-extension", "keep"),
        ] {
            assert!(
                headers.contains(&json!([name, STANDARD.encode(value)])),
                "{name}"
            );
        }
        assert!(!headers.iter().any(|entry| matches!(
            entry[0].as_str(),
            Some("authorization" | "cookie" | "chatgpt-account-id")
        )));
    }
}

#[tokio::test]
async fn video_routes_require_a_bearer_key_before_discovery_or_upload() {
    let router = api_router(ModelsExecution::new()).await;
    for path in [
        "/v1/openai/backend-api/files",
        "/v1/openai/backend-api/files/file_demo/uploaded",
        MCP,
    ] {
        let request = Request::post(path)
            .header("x-api-key", "sk_models_test")
            .body(Body::from(
                json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}).to_string(),
            ))
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
}

#[tokio::test]
async fn video_notifications_and_ping_are_stateless_after_authentication() {
    let router = api_router(ModelsExecution::new()).await;
    for method in ["notifications/initialized", "ping"] {
        let mut msg = json!({"jsonrpc":"2.0","method":method});
        let notification = method == "notifications/initialized";
        if !notification {
            msg["id"] = json!("call-a");
        }
        let request = Request::post(MCP)
            .header("authorization", "Bearer sk_models_test")
            .header("mcp-session-id", "untrusted")
            .body(Body::from(msg.to_string()))
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        assert!(!response.headers().contains_key("mcp-session-id"));
        if notification {
            assert_eq!(response.status(), StatusCode::ACCEPTED);
            continue;
        }
        assert_eq!(response.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 65536).await.unwrap()).unwrap();
        assert_eq!(body["id"], "call-a");
        assert_eq!(body["result"], json!({}));
    }
}
