//! 验证订阅查询的账号绑定、完整对象与标准字段

use super::{CodexBackendClient, CodexRequestContext, read_http_request, test_wire_profile};
use serde_json::json;
use std::time::Duration;
use tokio::{
    io::AsyncWriteExt as _,
    net::{TcpListener, TcpStream},
};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header, method, path, query_param},
};

fn client(base: &str) -> CodexBackendClient {
    CodexBackendClient::new(
        reqwest::Client::builder().no_proxy().build().unwrap(),
        base,
        test_wire_profile(),
    )
}

#[tokio::test]
async fn subscription_uses_exact_bound_account_and_preserves_the_upstream_object() {
    let server = MockServer::start().await;
    let account = "personal/account + A";
    let upstream = json!({
        "id":"subscription-not-account", "plan_type":"enterprise",
        "extension": {"facts": [false, null, 123.45, "new"]},
        "active_start":"2019-12-02T08:00:00+08:00",
        "account_id": account, "is_active": true, "is_delinquent": true,
        "became_delinquent_timestamp":"2019-12-05T08:00:00+08:00",
        "grace_period_end_timestamp": 1576022400,
        "active_until":" 2020-01-02T08:00:00+08:00 ", "will_renew":true,
        "billing_period":"monthly", "billing_currency":"USD"
    });
    Mock::given(method("GET"))
        .and(path("/backend-api/subscriptions"))
        .and(query_param("account_id", account))
        .and(header("chatgpt-account-id", account))
        .and(header("authorization", "Bearer fixture"))
        .and(header("accept", "*/*"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&upstream))
        .expect(1)
        .mount(&server)
        .await;
    let result = client(&format!("{}/backend-api", server.uri()))
        .fetch_subscription(
            CodexRequestContext::auxiliary(
                "Bearer fixture",
                Some(account),
                "subscription_test",
                None,
            ),
            account,
        )
        .await
        .unwrap();
    assert_eq!(
        result.upstream.expose_to_provider(),
        upstream.as_object().unwrap()
    );
    assert_eq!(
        result.starts_at.unwrap().to_rfc3339(),
        "2019-12-02T00:00:00+00:00"
    );
    assert_eq!(result.plan_type.as_deref(), Some("enterprise"));
    assert_eq!(result.is_active, Some(true));
    assert_eq!(result.is_delinquent, Some(true));
    assert_eq!(
        result.delinquent_since.unwrap().to_rfc3339(),
        "2019-12-05T00:00:00+00:00"
    );
    assert_eq!(result.grace_ends_at.unwrap().timestamp(), 1576022400);
    assert_eq!(result.billing_period.as_deref(), Some("monthly"));
    assert_eq!(result.billing_currency.as_deref(), Some("USD"));
    assert_eq!(
        result.expires_at.unwrap().to_rfc3339(),
        "2020-01-02T00:00:00+00:00"
    );
    assert_eq!(result.will_renew, Some(true));
}

#[tokio::test]
async fn subscription_without_period_preserves_unknown_payment_status() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "plan_type": "free", "active_until": null, "is_delinquent": "false",
            "grace_period_end_timestamp": 1_576_022_400_000_i64
        })))
        .expect(1)
        .mount(&server)
        .await;
    let result = client(&server.uri())
        .fetch_subscription(
            CodexRequestContext::auxiliary("Bearer fixture", Some("account"), "req", None),
            "account",
        )
        .await
        .unwrap();
    assert_eq!(result.plan_type.as_deref(), Some("free"));
    assert_eq!(result.expires_at, None);
    assert_eq!(result.is_delinquent, None);
    assert_eq!(result.grace_ends_at, None);
    assert_eq!(
        result.upstream.expose_to_provider()["grace_period_end_timestamp"],
        1_576_022_400_000_i64
    );
}

#[tokio::test]
async fn subscription_preserves_unknown_fields_without_a_recognized_plan_or_period() {
    for upstream in [
        json!({"active_until":"invalid","will_renew":false}),
        json!({"will_renew":true}),
        json!({"new_plan": {"period": [1, 2], "reason": null}}),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(&upstream))
            .expect(1)
            .mount(&server)
            .await;
        let subscription = client(&server.uri())
            .fetch_subscription(
                CodexRequestContext::auxiliary("Bearer fixture", Some("account"), "req", None),
                "account",
            )
            .await
            .unwrap();
        assert_eq!(subscription.expires_at, None);
        assert_eq!(subscription.plan_type, None);
        assert_eq!(
            subscription.upstream.expose_to_provider(),
            upstream.as_object().unwrap()
        );
    }
}

#[tokio::test]
async fn subscription_failures_are_unknown_without_retry() {
    for response in [
        ResponseTemplate::new(200).set_body_json(json!({
            "account_id": "different", "active_until":"2026-10-01T00:00:00Z"
        })),
        ResponseTemplate::new(204),
        ResponseTemplate::new(401),
        ResponseTemplate::new(403),
        ResponseTemplate::new(429),
        ResponseTemplate::new(500),
        ResponseTemplate::new(200).set_body_string("not json"),
        ResponseTemplate::new(200).set_body_json(json!([{"plan_type":"plus"}])),
        ResponseTemplate::new(200).set_body_json(json!(null)),
        ResponseTemplate::new(200).set_body_bytes(b"{\"plan_type\":\"\xff\"}".as_slice()),
        ResponseTemplate::new(200).set_body_string("x".repeat(65537)),
    ] {
        let server = MockServer::start().await;
        let official_server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&official_server)
            .await;
        Mock::given(method("GET"))
            .respond_with(response)
            .expect(1)
            .mount(&server)
            .await;
        assert!(
            client(&server.uri())
                .with_official_base_url(official_server.uri())
                .fetch_subscription(
                    CodexRequestContext::auxiliary("Bearer fixture", Some("account"), "req", None),
                    "account"
                )
                .await
                .is_none()
        );
    }
}

#[tokio::test]
async fn subscription_timeout_is_unknown_without_retry() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let official_server = MockServer::start().await;
    let test_client = client(&format!("http://{}", listener.local_addr().unwrap()))
        .with_official_base_url(official_server.uri());
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let mut request = tokio::spawn(async move {
        started_tx.send(tokio::time::Instant::now()).unwrap();
        test_client
            .fetch_subscription(
                CodexRequestContext::auxiliary("Bearer fixture", Some("account"), "req", None),
                "account",
            )
            .await
    });
    let _stream = accept_subscription_request(&listener).await;
    let started = started_rx.await.unwrap();

    // 连接已建立且上游已收到请求后才暂停时钟，避免虚拟时间抢跑网络 I/O
    tokio::time::pause();
    assert!(
        tokio::time::timeout_at(started + Duration::from_secs(4), &mut request)
            .await
            .is_err(),
        "the five-second budget is still available"
    );
    let result = tokio::time::timeout_at(started + Duration::from_millis(5_100), request)
        .await
        .expect("subscription must stop at its five-second deadline")
        .unwrap();
    assert!(result.is_none());
    tokio::time::resume();
    assert!(
        tokio::time::timeout(Duration::from_millis(1), listener.accept())
            .await
            .is_err(),
        "timeout must not retry the custom endpoint"
    );
    assert!(
        official_server
            .received_requests()
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn subscription_unknown_renewal_is_not_false_and_empty_account_does_not_request() {
    let server = MockServer::start().await;
    for renewal in [json!(null), json!("false"), json!(false)] {
        server.reset().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    json!({"active_until":"2026-10-01T00:00:00Z","will_renew":renewal}),
                ),
            )
            .expect(1)
            .mount(&server)
            .await;
        let result = client(&server.uri())
            .fetch_subscription(
                CodexRequestContext::auxiliary("Bearer fixture", Some("account"), "req", None),
                "account",
            )
            .await
            .unwrap();
        assert_eq!(result.will_renew, renewal.as_bool());
    }
    server.reset().await;
    assert!(
        client(&server.uri())
            .fetch_subscription(
                CodexRequestContext::auxiliary("Bearer fixture", None, "req", None),
                ""
            )
            .await
            .is_none()
    );
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn subscription_preserves_configured_backend_path_prefix() {
    let server = MockServer::start().await;
    Mock::given(path("/proxy/backend-api/subscriptions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"active_until":"2026-10-01T00:00:00Z"})),
        )
        .expect(1)
        .mount(&server)
        .await;
    assert!(
        client(&format!("{}/proxy/backend-api/", server.uri()))
            .fetch_subscription(
                CodexRequestContext::auxiliary("Bearer fixture", Some("account"), "req", None),
                "account"
            )
            .await
            .is_some()
    );
}

#[tokio::test]
async fn subscription_should_fallback_to_official_endpoint_when_custom_upstream_returns_404() {
    let custom_server = MockServer::start().await;
    let official_server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/backend-api/subscriptions"))
        .respond_with(ResponseTemplate::new(404))
        .expect(1)
        .mount(&custom_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/backend-api/subscriptions"))
        .and(query_param("account_id", "account"))
        .and(header("chatgpt-account-id", "account"))
        .and(header("authorization", "Bearer fixture"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "active_until": "2026-10-01T00:00:00Z"
        })))
        .expect(1)
        .mount(&official_server)
        .await;

    let test_client = client(&format!("{}/backend-api", custom_server.uri()))
        .with_official_base_url(format!("{}/backend-api", official_server.uri()));

    let result = test_client
        .fetch_subscription(
            CodexRequestContext::auxiliary("Bearer fixture", Some("account"), "req", None),
            "account",
        )
        .await;

    assert!(result.is_some());
    for server in [&custom_server, &official_server] {
        let requests = server.received_requests().await.unwrap();
        let headers = &requests[0].headers;
        assert_eq!(headers["accept"], "*/*");
        assert!(!headers.contains_key("origin"));
        assert!(!headers.contains_key("referer"));
        assert_eq!(headers["x-openai-web-frontend"], "codex_webview");
    }
}

#[tokio::test]
async fn subscription_official_not_found_should_not_repeat_the_request() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(404))
        .expect(1)
        .mount(&server)
        .await;

    assert!(
        client(&format!("{}/backend-api/", server.uri()))
            .with_official_base_url(format!("{}/backend-api", server.uri()))
            .fetch_subscription(
                CodexRequestContext::auxiliary("Bearer fixture", Some("account"), "req", None),
                "account",
            )
            .await
            .is_none()
    );
}

#[tokio::test]
async fn subscription_fallback_should_share_the_five_second_budget() {
    let custom_server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let official_server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let test_client = client(&format!("http://{}", custom_server.local_addr().unwrap()))
        .with_official_base_url(format!("http://{}", official_server.local_addr().unwrap()));
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let mut request = tokio::spawn(async move {
        started_tx.send(tokio::time::Instant::now()).unwrap();
        test_client
            .fetch_subscription(
                CodexRequestContext::auxiliary("Bearer fixture", Some("account"), "req", None),
                "account",
            )
            .await
    });
    let mut custom_stream = accept_subscription_request(&custom_server).await;
    let started = started_rx.await.unwrap();
    tokio::time::pause();
    assert!(
        tokio::time::timeout_at(started + Duration::from_secs(3), &mut request)
            .await
            .is_err()
    );

    // 404 之后恢复真实时钟完成第二次连接，回退请求收到后仍等待同一总期限
    tokio::time::resume();
    custom_stream
        .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let _official_stream = accept_subscription_request(&official_server).await;
    tokio::time::pause();
    let result = tokio::time::timeout_at(started + Duration::from_millis(5_100), request)
        .await
        .expect("the original request and fallback must share a five-second deadline")
        .unwrap();
    assert!(result.is_none());
}

async fn accept_subscription_request(listener: &TcpListener) -> TcpStream {
    tokio::time::timeout(Duration::from_secs(2), async {
        let (mut stream, _) = listener.accept().await.unwrap();
        let request = read_http_request(&mut stream).await;
        assert!(request.starts_with("GET /backend-api/subscriptions?account_id=account "));
        stream
    })
    .await
    .expect("subscription request must reach its endpoint")
}
