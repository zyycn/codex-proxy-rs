//! 实际上游请求保留业务头的多值字节，账号和传输字段由 AGY 重新构造

use base64::{Engine as _, engine::general_purpose::STANDARD};
use futures::TryStreamExt;
use gateway_core::{
    engine::provider::{Provider, ProviderRequest},
    operation::{Operation, RawJsonPayload, TokenCountRequest},
};
use serde_json::json;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

use crate::support::{Fixture, context, request};

#[tokio::test]
async fn native_and_translated_requests_forward_business_headers_with_account_identity() {
    let server = MockServer::start().await;
    let fixture = Fixture::new(&server.uri());
    let profile = crate::profile::Selection::parse(&crate::profile::object(json!({
        "client":"cli", "platform":"linux", "versionMode":"fixed", "clientVersion":"1.6.1"
    })))
    .unwrap()
    .resolve("1.6.1", Some(1048171266))
    .frozen();
    let ctx = || {
        context(
            profile.clone(),
            gateway_core::lifecycle::CancellationToken::new(),
        )
    };
    let reply = json!({"response":{"candidates":[{"content":{"role":"model","parts":[{"text":"ok"}]},"finishReason":"STOP"}]}});
    for (route, body, media) in [
        ("generateContent", reply.to_string(), "application/json"),
        (
            "streamGenerateContent",
            format!("data: {reply}\n\n"),
            "text/event-stream",
        ),
        (
            "countTokens",
            json!({"totalTokens":2}).to_string(),
            "application/json",
        ),
    ] {
        Mock::given(path(format!("/v1internal:{route}")))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, media))
            .mount(&server)
            .await;
    }
    let forbidden = [
        "authorization",
        "cookie",
        "cookie2",
        "x-goog-api-key",
        "x-goog-user-project",
        "x-aicode-account-track",
        "x-goog-api-client",
        "x-goog-ext-525006001-bin",
        "x-api-key",
        "api-key",
        "apikey",
        "x-serverless-authorization",
        "x-goog-authuser",
        "x-goog-quota-user",
        "x-goog-iap-jwt-assertion",
        "x-goog-authenticated-user-email",
        "x-goog-authenticated-user-id",
        "x-http-session-id",
        "x-session-id",
        "x-forwarded-for",
        "x-real-ip",
        "cf-access-jwt-assertion",
        "origin",
        "referer",
        "x-stainless-os",
        "content-encoding",
        "content-length",
        "x-request-id",
        "chatgpt-account-id",
        "x-codex-installation-id",
        "x-oai-attestation",
    ];
    let mut headers: Vec<_> = forbidden
        .iter()
        .map(|name| json!([name, STANDARD.encode("forbidden")]))
        .collect();
    headers.extend([
        // 下游客户端的管理员策略和认证类型不能覆盖当前账号的个人 OAuth 画像
        json!([
            "user-agent",
            STANDARD
                .encode("antigravity/cli/9.9.9 (auth_method=gateway; datacollection_opt_in=false)")
        ]),
        json!(["x-business-extension", STANDARD.encode(b"first\x80")]),
        json!(["x-business-extension", STANDARD.encode("second")]),
        json!(["x-goog-fieldmask", STANDARD.encode("candidates")]),
        json!(["traceparent", STANDARD.encode("original-trace")]),
    ]);
    let metadata = json!({"opaque_request_headers":headers});
    for (protocol, body) in [
        (
            gateway_protocol::genai::GENAI_PROTOCOL,
            json!({"contents":[], "hasFingerprintSet":true, "has_fingerprint_set":true}),
        ),
        (
            gateway_protocol::chat_completions::CHAT_PROTOCOL,
            json!({"model":"fixture-model","messages":[{"role":"user","content":"hello"}]}),
        ),
    ] {
        let input = super::affinity::session_request(protocol, body, metadata.clone());
        fixture
            .provider
            .clone()
            .execute(input, ctx())
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
    }
    let input = ProviderRequest::new(
        Operation::CountTokens(TokenCountRequest::from_raw_json(
            RawJsonPayload::new(
                gateway_protocol::genai::GENAI_PROTOCOL,
                br#"{"contents":[],"hasFingerprintSet":true}"#.as_slice().into(),
            )
            .unwrap()
            .with_context(metadata.as_object().unwrap().clone()),
        )),
        request(false).candidate().clone(),
    );
    fixture
        .provider
        .clone()
        .execute(input, ctx())
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 3);
    for request in requests {
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
        assert!(body["request"].get("hasFingerprintSet").is_none());
        assert!(body["request"].get("has_fingerprint_set").is_none());
        let values: Vec<_> = request
            .headers
            .get_all("x-business-extension")
            .iter()
            .map(|value| value.as_bytes())
            .collect();
        assert_eq!(values, vec![b"first\x80".as_slice(), b"second"]);
        assert_eq!(request.headers["traceparent"], "original-trace");
        assert_eq!(request.headers["x-goog-fieldmask"], "candidates");
        assert_eq!(request.headers["authorization"], "Bearer fixture-access");
        assert_eq!(request.headers["content-type"], "application/json");
        assert_eq!(
            request.headers["user-agent"],
            "antigravity/cli/1.6.1 (aidev_client; os_type=linux; arch=amd64; cl=1048171266; auth_method=consumer)"
        );
        for name in forbidden {
            if !matches!(name, "authorization" | "content-length") {
                assert!(!request.headers.contains_key(name), "unexpected {name}");
            }
        }
    }
}

#[tokio::test]
async fn passthrough_forwards_only_supplied_client_headers_and_keeps_account_credentials() {
    for api_key in [false, true] {
        let server = MockServer::start().await;
        let fixture = Fixture::new(&server.uri());
        let options = crate::profile::options();
        let mut pass = options.expose_to_provider()["passthroughConfiguration"].clone();
        pass["systemPrompt"] = json!("Retain prompt");
        let profile = fixture
            .provider
            .resolve_request_profile(&crate::profile::object(pass.clone()))
            .unwrap();
        pass["client"] = json!("cli");
        assert!(
            fixture
                .provider
                .resolve_request_profile(&crate::profile::object(pass))
                .is_err()
        );
        let reply = json!({"candidates":[{"content":{"role":"model","parts":[{"text":"ok"}]},"finishReason":"STOP"}]});
        let (route, body) = if api_key {
            fixture
                .store
                .use_api_key(&format!("{}/v1beta/", server.uri()));
            ("/v1beta/models/fixture-model:generateContent", reply)
        } else {
            ("/v1internal:generateContent", json!({"response":reply}))
        };
        Mock::given(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(2)
            .mount(&server)
            .await;
        for headers in [
            json!([
                ["user-agent", STANDARD.encode("downstream/2.1")],
                ["x-goog-api-client", STANDARD.encode("test-sdk/2")],
                ["x-goog-user-project", STANDARD.encode("other-project")],
                ["X-Aicode-Account-Track", STANDARD.encode("business")],
                ["X-Http-Session-Id", STANDARD.encode("local-session")],
                ["X-Forwarded-For", STANDARD.encode("192.0.2.1")],
                ["X-Goog-AuthUser", STANDARD.encode("3")],
                ["authorization", STANDARD.encode("Bearer other-access")],
            ]),
            json!([]),
        ] {
            let input = super::affinity::session_request(
                gateway_protocol::genai::GENAI_PROTOCOL,
                json!({"contents":[]}),
                json!({"opaque_request_headers":headers}),
            );
            fixture
                .provider
                .clone()
                .execute(
                    input,
                    context(
                        profile.clone(),
                        gateway_core::lifecycle::CancellationToken::new(),
                    ),
                )
                .await
                .unwrap()
                .try_collect::<Vec<_>>()
                .await
                .unwrap();
        }
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests[0].headers["user-agent"], "downstream/2.1");
        assert_eq!(requests[0].headers["x-goog-api-client"], "test-sdk/2");
        assert_eq!(
            requests[0].headers.contains_key("x-http-session-id"),
            api_key
        );
        assert!(!requests[1].headers.contains_key("user-agent"));
        assert!(!requests[1].headers.contains_key("x-goog-api-client"));
        for req in requests {
            assert!(!req.headers.contains_key("x-goog-user-project"));
            assert!(!req.headers.contains_key("x-aicode-account-track"));
            if api_key {
                assert_eq!(req.headers["x-goog-api-key"], "fixture-key");
                assert!(!req.headers.contains_key("authorization"));
            } else {
                assert_eq!(req.headers["authorization"], "Bearer fixture-access");
                assert!(!req.headers.contains_key("x-forwarded-for"));
                assert!(!req.headers.contains_key("x-goog-authuser"));
            }
            let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
            assert_eq!(body.to_string().contains("Retain prompt"), !api_key);
        }
    }
}
