//! Responses WebSocket 事件转发、错误去重与连接恢复测试

use std::collections::VecDeque;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use axum::http::{StatusCode, header::AUTHORIZATION};
use bytes::Bytes;
use futures::{SinkExt, StreamExt, future::BoxFuture};
use gateway_core::engine::middleware::{
    FrozenMiddlewarePlan, MiddlewareContext, MiddlewareError, MiddlewareNext, MiddlewarePlan,
    MiddlewareRequest, MiddlewareResponse, websocket,
};
use gateway_core::engine::{CommitRequirement, CoordinatedEvent, EngineError};
use gateway_core::error::{
    ClientVisibleUpstreamError, ClientVisibleUpstreamResponse, ProviderError, ProviderErrorKind,
};
use gateway_core::event::{ProtocolWireEvent, ProviderEvent, ProviderResponseHeader};
use gateway_core::routing::extensions::{ExtensionSetId, ExtensionSetLease, ExtensionSetReference};
use gateway_core::upstream::{OpaqueUpstreamValue, UpstreamSendState};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};

use super::{AtomicFailureExecution, AtomicFailureTrace};
use crate::data_plane::middleware::{RequestMiddleware, ResponseFrameAction};
use crate::data_plane::{api_router, authenticated_client};

type TestSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

// 全部使用合成响应事实和真实 API 路由，不读取账号、日志或请求转储
struct TestServer(tokio::task::JoinHandle<()>);

impl Drop for TestServer {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn connect(
    trace: Arc<AtomicFailureTrace>,
    response_headers: Vec<ProviderResponseHeader>,
) -> (TestSocket, TestServer) {
    connect_with_headers(trace, response_headers, axum::http::HeaderMap::new()).await
}

async fn connect_with_headers(
    trace: Arc<AtomicFailureTrace>,
    response_headers: Vec<ProviderResponseHeader>,
    opening_headers: axum::http::HeaderMap,
) -> (TestSocket, TestServer) {
    let plan = trace.middleware.clone();
    let execution = Arc::new(AtomicFailureExecution {
        client: authenticated_client("sk_ws_atomic"),
        trace,
        response_headers,
        fail_before_first_event: false,
    });
    let mut app = api_router(execution).await;
    if let Some(plan) = plan {
        app = app.layer(axum::Extension(plan));
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind local API");
    let address = listener.local_addr().unwrap();
    let server = TestServer(tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve local API");
    }));
    let mut request = format!("ws://{address}/v1/responses")
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert(AUTHORIZATION, "Bearer sk_ws_atomic".parse().unwrap());
    request.headers_mut().extend(opening_headers);
    let (socket, response) = connect_async(request).await.expect("upgrade WebSocket");
    assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
    (socket, server)
}

async fn send_request(socket: &mut TestSocket) {
    socket
        .send(Message::Text(
            json!({"type": "response.create", "model": "model-a", "input": "synthetic"})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
}

async fn next_event(socket: &mut TestSocket) -> Value {
    let frame = tokio::time::timeout(Duration::from_secs(2), socket.next())
        .await
        .expect("event timeout")
        .expect("connection remains open")
        .expect("valid frame");
    let Message::Text(text) = frame else {
        panic!("expected a JSON text frame, got {frame:?}");
    };
    serde_json::from_str(&text).expect("JSON event")
}

async fn next_error(socket: &mut TestSocket) -> Value {
    let first = next_event(socket).await;
    let error = if first["type"] == "response.metadata" {
        next_event(socket).await
    } else {
        first
    };
    assert_eq!(error["type"], "error");
    error
}

async fn assert_no_duplicate_failure(socket: &mut TestSocket) {
    // 无效创建帧仍走串行队列，以本地业务校验作为本轮收敛后的屏障
    socket
        .send(Message::Text(
            json!({"type":"response.create","model":"model-a","stream":false})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let error = next_event(socket).await;
    assert_eq!(error["error"]["code"], "invalid_value");
    assert_eq!(error["error"]["param"], "stream");
    assert_eq!(error["status"], 400);
    assert_eq!(error["headers"]["x-request-id"], error["request_id"]);
    assert_eq!(
        error["headers"]["x-gateway-request-id"],
        error["request_id"]
    );
}

async fn initial_error(error: EngineError, response_headers: Vec<ProviderResponseHeader>) -> Value {
    let trace = Arc::new(AtomicFailureTrace {
        pending_errors: Mutex::new(VecDeque::from([error])),
        ..AtomicFailureTrace::default()
    });
    let (mut socket, _server) = connect(Arc::clone(&trace), response_headers).await;
    send_request(&mut socket).await;
    let error = next_error(&mut socket).await;
    assert!(!trace.committed.load(Ordering::Acquire));
    assert!(trace.finalized.load(Ordering::Acquire));
    assert_eq!(error["request_id"], "req_ws_atomic");
    assert_eq!(error["headers"]["x-gateway-request-id"], "req_ws_atomic");
    assert_no_duplicate_failure(&mut socket).await;
    socket.close(None).await.unwrap();
    error
}

async fn error_after_created(error: EngineError) -> Value {
    let trace = Arc::new(AtomicFailureTrace {
        first_batch: Mutex::new(Some(CoordinatedEvent::single(
            super::created_event().with_replayable_prelude(),
            CommitRequirement::CommitBeforeDelivery,
        ))),
        pending_errors: Mutex::new(VecDeque::from([error])),
        ..AtomicFailureTrace::default()
    });
    let (mut socket, _server) = connect(Arc::clone(&trace), Vec::new()).await;
    send_request(&mut socket).await;
    assert_eq!(next_event(&mut socket).await["type"], "response.metadata");
    assert_eq!(next_event(&mut socket).await["type"], "response.created");
    let after_created = next_error(&mut socket).await;
    assert!(trace.committed.load(Ordering::Acquire));
    assert_no_duplicate_failure(&mut socket).await;
    socket.close(None).await.unwrap();
    after_created
}

fn header(name: &str, value: &'static [u8]) -> ProviderResponseHeader {
    ProviderResponseHeader::new(name, Bytes::from_static(value))
}

fn upstream_failure(
    status: u16,
    body: &'static [u8],
    headers: Vec<ProviderResponseHeader>,
) -> ProviderError {
    ProviderError::new(ProviderErrorKind::Unavailable, UpstreamSendState::Sent)
        .with_status(status)
        .with_client_visible_upstream_response(
            ClientVisibleUpstreamResponse::new(status, None, Bytes::from_static(body))
                .with_headers(headers),
        )
}

#[derive(Debug)]
struct InspectFailureMiddleware(Arc<AtomicUsize>);

impl ExtensionSetLease for InspectFailureMiddleware {
    fn is_ready(&self) -> bool {
        true
    }
}

impl MiddlewarePlan for InspectFailureMiddleware {
    fn has_websocket(&self) -> bool {
        true
    }

    fn matches_websocket(&self, error_code: Option<&str>) -> bool {
        error_code == Some("concurrency_queue_timeout")
    }

    fn handle_websocket(
        &self,
        context: websocket::Context,
        mut message: websocket::Message,
        next: websocket::Next,
    ) -> BoxFuture<'static, Result<Option<websocket::Message>, MiddlewareError>> {
        assert_eq!(context.direction, websocket::Direction::Outgoing);
        let mut event: Value = serde_json::from_slice(&message.payload).unwrap();
        assert_eq!(
            event["error"]["code"],
            context.error_code.as_deref().unwrap()
        );
        event["seen_by_subscriber"] = json!(true);
        message.payload = Bytes::from(serde_json::to_vec(&event).unwrap());
        next.run(message)
    }

    fn handle(
        &self,
        _: MiddlewareContext,
        request: MiddlewareRequest,
        next: MiddlewareNext,
    ) -> BoxFuture<'static, Result<MiddlewareResponse, MiddlewareError>> {
        let drops = Arc::clone(&self.0);
        Box::pin(async move {
            let response = next.run(request).await?;
            assert_eq!(
                drops.load(Ordering::Acquire),
                0,
                "next must retain the failed execution until the onion chain returns"
            );
            assert_eq!(response.status_code(), 429);
            Ok(response)
        })
    }
}

#[tokio::test]
async fn initial_failure_retains_execution_until_request_middleware_returns() {
    let drops = Arc::new(AtomicUsize::new(0));
    let middleware = Arc::new(InspectFailureMiddleware(Arc::clone(&drops)));
    let trace = Arc::new(AtomicFailureTrace {
        pending_errors: Mutex::new(VecDeque::from([EngineError::Provider(ProviderError::new(
            ProviderErrorKind::ConcurrencyQueueTimeout,
            UpstreamSendState::NotSent,
        ))])),
        session_drops: Arc::clone(&drops),
        middleware: Some(FrozenMiddlewarePlan::new(
            middleware.clone(),
            ExtensionSetReference::new(
                ExtensionSetId::new("failure-inspector".to_owned()).unwrap(),
                middleware,
            ),
        )),
        ..AtomicFailureTrace::default()
    });
    let (mut socket, _server) = connect(Arc::clone(&trace), vec![]).await;
    send_request(&mut socket).await;
    let error = next_error(&mut socket).await;
    assert_eq!(error["status"], 429);
    assert_eq!(error["error"]["code"], "concurrency_queue_timeout");
    assert_eq!(error["seen_by_subscriber"], true);
    assert_no_duplicate_failure(&mut socket).await;
    assert_eq!(drops.load(Ordering::Acquire), 1);
    assert!(!trace.committed.load(Ordering::Acquire));
    socket.close(None).await.unwrap();
}

#[tokio::test]
async fn initial_http_or_opening_failure_preserves_status_and_structured_error() {
    // 分类故意都用 Unavailable：不能把收到的 401/429/500 等按网关分类改成 502
    for status in [302, 400, 401, 403, 429, 500, 502, 503] {
        let provider = upstream_failure(
            status,
            br#"{"error":{"message":"synthetic upstream marker","code":"custom_code","type":"custom_type"}}"#,
            vec![header("x-request-id", b"req_current"), header("retry-after", b"7")],
        )
        .with_client_visible_upstream_error(ClientVisibleUpstreamError::new(
            "synthetic upstream marker",
            Some("custom_code".to_owned()),
            Some("custom_type".to_owned()),
        ));
        let error = initial_error(EngineError::Provider(provider), Vec::new()).await;
        assert_eq!(error["status"], status);
        assert_eq!(
            error["error"],
            json!({
                "message": "synthetic upstream marker", "code": "custom_code", "type": "custom_type",
            })
        );
        assert_eq!(error["headers"]["x-request-id"], "req_current");
        assert_eq!(error["headers"]["retry-after"], "7");
    }
}

#[tokio::test]
async fn non_structured_bodies_use_safe_fallback_without_losing_status_or_ids() {
    for body in [
        b"<html>synthetic-private-body-marker</html>".as_slice(),
        b"synthetic-private-body-marker",
        b"",
        br#""synthetic-private-body-marker""#,
        br#"{"error":"synthetic-private-body-marker"}"#,
        br#"{"detail":"synthetic-private-body-marker"}"#,
        br#"{"error":{"code":"synthetic-private-body-marker"}}"#,
    ] {
        let provider = upstream_failure(
            503,
            body,
            vec![header("x-request-id", b"req_body_fallback")],
        );
        let error = initial_error(EngineError::Provider(provider), Vec::new()).await;
        assert_eq!(error["status"], 503);
        assert_eq!(error["headers"]["x-request-id"], "req_body_fallback");
        assert_eq!(
            error["error"],
            json!({
                "message": "Upstream service is unavailable.",
                "code": "upstream_unavailable",
                "type": "server_error",
            })
        );
        assert!(!error.to_string().contains("synthetic-private-body-marker"));
    }
}

#[tokio::test]
async fn initial_capacity_failure_offers_client_retry_with_upstream_correlation() {
    for code in ["server_is_overloaded", "slow_down"] {
        for status in [400, 429, 503] {
            let provider = upstream_failure(
                status,
                b"",
                vec![
                    header("x-request-id", b"req_capacity"),
                    header("retry-after", b"7"),
                    header("retry-after-ms", b"7000"),
                ],
            )
            .with_client_visible_upstream_error(ClientVisibleUpstreamError::new(
                "busy",
                Some(code.to_owned()),
                Some("service_unavailable_error".to_owned()),
            ));
            let error = initial_error(EngineError::Provider(provider), Vec::new()).await;
            assert_eq!(error["status"], 503);
            assert_eq!(error["error"]["code"], "server_error");
            assert_eq!(error["error"]["message"], "busy");
            assert_eq!(error["headers"]["x-request-id"], "req_capacity");
            assert_eq!(error["headers"]["retry-after"], "7");
            assert_eq!(error["headers"]["retry-after-ms"], "7000");
        }
    }
}

#[tokio::test]
async fn classified_capacity_error_without_special_code_returns_retryable_websocket_status() {
    let provider = ProviderError::new(
        ProviderErrorKind::UpstreamCapacityUnavailable,
        UpstreamSendState::Sent,
    )
    .with_status(400)
    .with_client_visible_upstream_error(ClientVisibleUpstreamError::new(
        "Selected model is at capacity. Please try a different model.",
        None,
        Some("server_error".to_owned()),
    ));
    let error = initial_error(EngineError::Provider(provider), Vec::new()).await;
    assert_eq!(error["status"], 503);
    assert_eq!(error["error"]["code"], "upstream_unavailable");
    assert_eq!(
        error["error"]["message"],
        "Selected model is at capacity. Please try a different model."
    );
}

#[tokio::test]
async fn final_failure_headers_take_precedence_over_observed_opening_headers() {
    for name in ["x-oai-request-id", "x-openai-request-id", "x-ms-request-id"] {
        let provider = upstream_failure(403, b"", vec![header(name, b"req_final")])
            .with_status(502)
            .with_upstream_request_id(OpaqueUpstreamValue::new("req_stale_fact"));
        let error = initial_error(
            EngineError::Provider(provider),
            vec![
                header("x-request-id", b"req_old_opening"),
                header("x-codex-turn-state", b"old-turn-state"),
            ],
        )
        .await;
        assert_eq!(error["status"], 403);
        assert_eq!(error["headers"][name], "req_final");
        assert!(error["headers"].get("x-request-id").is_none());
        assert!(!error.to_string().contains("req_old_opening"));
        assert!(!error.to_string().contains("req_stale_fact"));
        assert!(!error.to_string().contains("old-turn-state"));
    }
}

#[tokio::test]
async fn provider_failure_facts_survive_without_a_complete_http_response() {
    let provider = ProviderError::new(ProviderErrorKind::Transport, UpstreamSendState::Ambiguous)
        .with_status(429)
        .with_upstream_request_id(OpaqueUpstreamValue::new("req_body_read_failed"));
    let error = initial_error(
        EngineError::Provider(provider),
        vec![
            header("x-request-id", b"req_old"),
            header("x-oai-request-id", b"req_old_alias"),
            header("x-openai-request-id", b"req_old_openai"),
            header("x-ms-request-id", b"req_old_ms"),
            header("x-codex-turn-state", b"observed-turn-state"),
        ],
    )
    .await;
    assert_eq!(error["status"], 429);
    assert_eq!(error["headers"]["x-request-id"], "req_body_read_failed");
    assert_eq!(
        error["headers"]["x-codex-turn-state"],
        "observed-turn-state"
    );
    assert!(error["headers"].get("x-oai-request-id").is_none());
    assert!(error["headers"].get("x-openai-request-id").is_none());
    assert!(error["headers"].get("x-ms-request-id").is_none());
    assert_eq!(
        error["error"]["message"],
        "Communication with the upstream service failed."
    );

    // 没有明确客户端响应时，流中断仍按网关的传输错误返回
    let transport = ProviderError::new(ProviderErrorKind::Transport, UpstreamSendState::Ambiguous)
        .with_status(429);
    let error = error_after_created(EngineError::Provider(transport)).await;
    assert_eq!(error["status"], 502);
}

#[tokio::test]
async fn initial_error_headers_apply_the_response_security_boundary() {
    let provider = upstream_failure(
        502,
        b"",
        vec![
            header("X-Request-Id", b"req_safe"),
            header("x-gateway-request-id", b"upstream-cannot-claim-gateway-id"),
            header("X-Models-ETag", b"catalog"),
            header("x-model-etag", b"row"),
            header("x-future-header", b"first"),
            header("x-future-header", b"second"),
            header("cf-ray", b"synthetic-ray"),
            header("retry-after", b"11"),
            header("authorization", b"synthetic-private-header-marker"),
            header("set-cookie", b"synthetic-private-header-marker"),
            header("chatgpt-account-id", b"synthetic-private-header-marker"),
            header(
                "x-codex-installation-id",
                b"synthetic-private-header-marker",
            ),
            header("connection", b"x-private-hop"),
            header("x-private-hop", b"synthetic-private-header-marker"),
            header("sec-websocket-accept", b"synthetic-private-header-marker"),
            header("content-length", b"123"),
            header("content-type", b"text/html"),
            header("bad\0name", b"synthetic-private-header-marker"),
            header("x-bad-value", b"synthetic-private-header-marker\r\n"),
            header("x-non-utf8", b"\xff"),
        ],
    );
    let error = initial_error(EngineError::Provider(provider), Vec::new()).await;
    assert_eq!(
        error["headers"],
        json!({
            "x-request-id": "req_safe",
            "x-gateway-request-id": "req_ws_atomic",
            "x-future-header": "second",
            "cf-ray": "synthetic-ray",
            "retry-after": "11",
        })
    );
}

#[tokio::test]
async fn initial_error_without_upstream_facts_keeps_the_local_contract() {
    for (error, status, code) in [
        (EngineError::Deadline, 504, "request_timeout"),
        (EngineError::EmptyRoutingPlan, 503, "no_available_provider"),
        (
            EngineError::Provider(ProviderError::new(
                ProviderErrorKind::Transport,
                UpstreamSendState::NotSent,
            )),
            502,
            "upstream_unavailable",
        ),
    ] {
        let error = initial_error(error, Vec::new()).await;
        assert_eq!(error["status"], status);
        assert_eq!(error["error"]["code"], code);
        assert_eq!(error["headers"]["x-request-id"], "req_ws_atomic");
    }
}

#[tokio::test]
async fn initial_error_never_uses_a_success_or_upgrade_status_as_an_error_status() {
    for status in [0, 99, 101, 200, 204] {
        let error = initial_error(
            EngineError::Provider(upstream_failure(status, b"", Vec::new())),
            Vec::new(),
        )
        .await;
        assert_eq!(error["status"], 502);
    }
}

#[tokio::test]
async fn opening_ids_stay_in_metadata_but_do_not_identify_initial_failures() {
    for (failure, status) in [
        (EngineError::Deadline, 504),
        (
            EngineError::Provider(ProviderError::new(
                ProviderErrorKind::Transport,
                UpstreamSendState::Ambiguous,
            )),
            502,
        ),
    ] {
        let trace = Arc::new(AtomicFailureTrace {
            pending_errors: Mutex::new(VecDeque::from([failure])),
            ..AtomicFailureTrace::default()
        });
        let (mut socket, _server) = connect(
            trace,
            vec![
                header("x-request-id", b"req_old_opening"),
                header("x-oai-request-id", b"req_observed"),
                header("x-openai-request-id", b"req_observed_openai"),
                header("x-ms-request-id", b"req_observed_ms"),
                header("x-codex-turn-state", b"observed-turn-state"),
                header("x-models-etag", br#"W/"upstream-catalog""#),
                header("X-Model-Etag", b"upstream-row"),
                header("x-future-header", b"future-value"),
            ],
        )
        .await;
        send_request(&mut socket).await;
        // metadata 仍交付原会话观测；opening ID 不能因此成为当前失败的请求身份
        assert_eq!(
            next_event(&mut socket).await,
            json!({
                "type": "response.metadata",
                "headers": {
                    "x-request-id": "req_old_opening",
                    "x-oai-request-id": "req_observed",
                    "x-openai-request-id": "req_observed_openai",
                    "x-ms-request-id": "req_observed_ms",
                    "x-codex-turn-state": "observed-turn-state",
                    "x-future-header": "future-value",
                },
            })
        );
        let error = next_event(&mut socket).await;
        assert_eq!(error["type"], "error");
        assert_eq!(error["status"], status);
        assert_eq!(error["request_id"], "req_ws_atomic");
        assert_eq!(
            error["headers"],
            json!({
                "x-request-id": "req_ws_atomic",
                "x-gateway-request-id": "req_ws_atomic",
                "x-codex-turn-state": "observed-turn-state",
                "x-future-header": "future-value",
            })
        );
        assert_no_duplicate_failure(&mut socket).await;
        socket.close(None).await.unwrap();
    }
}

#[tokio::test]
async fn metadata_prefers_readable_upstream_aliases_before_the_model_id() {
    let cases: &[(&str, &[u8], Option<&str>)] = &[
        ("x-oai-request-id", b"req_oai", Some("req_oai")),
        ("X-OpenAI-Request-ID", b"req_openai", Some("req_openai")),
        ("x-ms-request-id", b"req_ms", Some("req_ms")),
        ("x-ms-request-id", b" \t ", None),
        ("x-ms-request-id", b"\xc3\xa9", None),
    ];
    for (name, value, expected) in cases {
        let trace = Arc::new(AtomicFailureTrace {
            pending_errors: Mutex::new(VecDeque::from([EngineError::Deadline])),
            ..AtomicFailureTrace::default()
        });
        let (mut socket, _server) = connect(
            Arc::clone(&trace),
            vec![header("x-request-id", b"\xff"), header(name, value)],
        )
        .await;
        send_request(&mut socket).await;
        let metadata = next_event(&mut socket).await;
        assert_eq!(metadata["type"], "response.metadata");
        let model_id = trace.prepared_request_id.lock().unwrap().clone().unwrap();
        assert_eq!(
            metadata["headers"]["x-request-id"],
            expected.unwrap_or(&model_id)
        );
        assert_eq!(
            metadata["headers"][name.to_ascii_lowercase()].as_str(),
            *expected
        );
        let error = next_event(&mut socket).await;
        assert_eq!(error["type"], "error");
        assert_eq!(error["headers"]["x-request-id"], "req_ws_atomic");
        assert_eq!(error["headers"]["x-gateway-request-id"], "req_ws_atomic");
        assert!(error["headers"].get(name.to_ascii_lowercase()).is_none());
        socket.close(None).await.unwrap();
    }
}

#[tokio::test]
async fn dropping_the_first_websocket_batch_only_releases_nonterminal_delivery() {
    for (raw, status, expected_discards, reads) in [
        (json!({"type": "response.future_metadata"}), 429, 1, 2),
        (
            json!({
                "type": "response.completed",
                "response": {"id": "resp_ws_atomic", "status": "completed", "output": []},
            }),
            500,
            0,
            1,
        ),
    ] {
        let event = ProviderEvent::wire(
            ProtocolWireEvent::json(
                "openai",
                Some(raw["type"].as_str().unwrap().to_owned()),
                raw,
            )
            .unwrap(),
        );
        let middleware = Arc::new(
            RequestMiddleware {
                expected_operation: Some(gateway_core::operation::OperationKind::Generate),
                ..Default::default()
            }
            .with_response_actions(vec![ResponseFrameAction::Drop]),
        );
        let trace = Arc::new(AtomicFailureTrace {
            first_batch: Mutex::new(Some(CoordinatedEvent::single(
                event,
                CommitRequirement::CommitBeforeDelivery,
            ))),
            discards: Some(AtomicUsize::new(0)),
            middleware: Some(middleware.frozen()),
            ..Default::default()
        });
        let (mut socket, _server) = connect(Arc::clone(&trace), Vec::new()).await;
        send_request(&mut socket).await;

        // 非终态被过滤后仍需读取同一次执行的限流错误，终态被移除则拒绝交付
        let error = next_event(&mut socket).await;
        assert_eq!(error["type"], "error");
        assert_eq!(error["status"], status);
        assert_no_duplicate_failure(&mut socket).await;
        assert_eq!(trace.starts.load(Ordering::Acquire), 1);
        assert_eq!(trace.next_calls.load(Ordering::Acquire), reads);
        assert_eq!(
            trace.discards.as_ref().unwrap().load(Ordering::Acquire),
            expected_discards
        );
        assert_eq!(trace.session_drops.load(Ordering::Acquire), 1);
        assert!(!trace.committed.load(Ordering::Acquire));
        assert!(trace.finalized.load(Ordering::Acquire));
        socket.close(None).await.unwrap();
    }
}

#[tokio::test]
async fn header_only_request_middleware_updates_websocket_turn_context() {
    let middleware = Arc::new(RequestMiddleware {
        expected_operation: Some(gateway_core::operation::OperationKind::Generate),
        request_update: Some(|request| {
            let (protocol, mut headers, body) = request.clone().into_parts();
            headers.push(gateway_core::engine::middleware::MiddlewareHeader::new(
                "x-codex-turn-state",
                Bytes::from_static(b"rewritten-turn"),
            ));
            request
                .replace_parts(protocol, headers, body, None)
                .unwrap()
        }),
        ..Default::default()
    });
    let trace = Arc::new(AtomicFailureTrace {
        middleware: Some(middleware.frozen()),
        pending_errors: Mutex::new(VecDeque::from([EngineError::Provider(upstream_failure(
            502,
            b"",
            Vec::new(),
        ))])),
        ..Default::default()
    });
    let (mut socket, _server) = connect(Arc::clone(&trace), Vec::new()).await;
    send_request(&mut socket).await;
    next_error(&mut socket).await;
    assert_eq!(
        trace.request_turn_headers.lock().unwrap().as_slice(),
        [[Some("rewritten-turn".to_owned()), None, None, None]]
    );
    socket.close(None).await.unwrap();
}

#[tokio::test]
async fn request_middleware_cannot_reuse_decoded_facts_after_replacing_a_websocket_frame() {
    let middleware = Arc::new(RequestMiddleware {
        expected_operation: Some(gateway_core::operation::OperationKind::Generate),
        request_update: Some(|request| {
            let (protocol, headers, _) = request.clone().into_parts();
            request
                .replace_parts(protocol, headers, Bytes::from_static(b"{}"), None)
                .unwrap()
        }),
        ..Default::default()
    });
    let trace = Arc::new(AtomicFailureTrace {
        middleware: Some(middleware.frozen()),
        ..Default::default()
    });
    let (mut socket, _server) = connect(Arc::clone(&trace), Vec::new()).await;
    send_request(&mut socket).await;
    next_error(&mut socket).await;
    assert_eq!(trace.starts.load(Ordering::Acquire), 0);
    socket.close(None).await.unwrap();
}

#[tokio::test]
async fn errors_on_a_reused_connection_keep_their_own_upstream_ids() {
    let errors = ["req_first", "req_second"].map(|request_id| {
        EngineError::Provider(
            upstream_failure(502, b"", Vec::new())
                .with_upstream_request_id(OpaqueUpstreamValue::new(request_id)),
        )
    });
    let trace = Arc::new(AtomicFailureTrace {
        pending_errors: Mutex::new(VecDeque::from(errors)),
        ..AtomicFailureTrace::default()
    });
    let mut opening = axum::http::HeaderMap::new();
    opening.insert(
        "x-codex-turn-state",
        axum::http::HeaderValue::from_static("opening"),
    );
    opening.insert(
        "x-codex-turn-metadata",
        axum::http::HeaderValue::from_static(r#"{"request_kind":"turn"}"#),
    );
    opening.insert(
        "x-openai-subagent",
        axum::http::HeaderValue::from_static("guardian"),
    );
    opening.insert(
        "x-codex-guardian",
        axum::http::HeaderValue::from_static("reviewer"),
    );
    let (mut socket, _server) = connect_with_headers(Arc::clone(&trace), Vec::new(), opening).await;
    for request_id in ["req_first", "req_second"] {
        send_request(&mut socket).await;
        let error = next_error(&mut socket).await;
        assert_eq!(error["headers"]["x-request-id"], request_id);
        assert_eq!(error["headers"]["x-gateway-request-id"], "req_ws_atomic");
    }
    assert_eq!(
        *trace.request_turn_headers.lock().unwrap(),
        [
            [
                Some("opening".to_owned()),
                Some(r#"{"request_kind":"turn"}"#.to_owned()),
                Some("guardian".to_owned()),
                Some("incomplete".to_owned()),
            ],
            [None, None, None, None]
        ]
    );
    assert_no_duplicate_failure(&mut socket).await;
    socket.close(None).await.unwrap();
}

#[tokio::test]
async fn deliverable_business_failures_are_not_rewritten_or_followed_by_a_second_error() {
    for raw in [
        json!({
            "type": "error",
            "status": 429,
            "headers": {"x-request-id": "req_raw"},
            "error": {"message": "raw marker", "type": "custom_type", "code": "custom_code"},
            "future": {"keep": true},
        }),
        json!({
            "type": "response.failed",
            "response": {
                "id": "resp_raw",
                "status": "failed",
                "error": {"message": "raw marker", "code": "custom_code"},
            },
            "future": {"keep": true},
        }),
    ] {
        let event = ProviderEvent::wire(
            ProtocolWireEvent::json(
                "openai",
                Some(raw["type"].as_str().unwrap().to_owned()),
                raw.clone(),
            )
            .unwrap(),
        );
        let trace = Arc::new(AtomicFailureTrace {
            first_batch: Mutex::new(Some(
                CoordinatedEvent::try_batch(vec![event], CommitRequirement::CommitBeforeDelivery)
                    .unwrap(),
            )),
            ..AtomicFailureTrace::default()
        });
        let (mut socket, _server) = connect(Arc::clone(&trace), Vec::new()).await;
        send_request(&mut socket).await;
        assert_eq!(next_event(&mut socket).await["type"], "response.metadata");
        assert_eq!(next_event(&mut socket).await, raw);
        assert_no_duplicate_failure(&mut socket).await;
        assert!(trace.committed.load(Ordering::Acquire));
        assert!(trace.finalized.load(Ordering::Acquire));
        assert_eq!(trace.next_calls.load(Ordering::Acquire), 2);
        socket.close(None).await.unwrap();
    }
}

#[tokio::test]
async fn quota_recovery_preserves_the_client_projection_before_and_after_created() {
    let detail = json!({"message":"Previous response was not found. Retrying the full request.","code":"previous_response_not_found","type":"invalid_request_error"});
    let failure = || {
        EngineError::Provider(
            ProviderError::new(ProviderErrorKind::QuotaExhausted, UpstreamSendState::Sent)
                .with_status(429)
                .with_retry_after(Duration::from_secs(129_600))
                .with_client_visible_upstream_error(ClientVisibleUpstreamError::new(
                    detail["message"].as_str().unwrap(),
                    Some("previous_response_not_found".to_owned()),
                    Some("invalid_request_error".to_owned()),
                ))
                .with_client_visible_upstream_response(
                    ClientVisibleUpstreamResponse::new(
                        400,
                        Some(b"application/json".to_vec()),
                        Bytes::from(
                            json!({"error":detail, "headers":{"Retry-After-Ms":"777"}}).to_string(),
                        ),
                    )
                    .with_headers(vec![header("x-request-id", b"req-quota-rejected")]),
                ),
        )
    };
    let initial = initial_error(failure(), Vec::new()).await;
    let after_created = error_after_created(failure()).await;
    for error in [initial, after_created] {
        assert_eq!(error["status"], 400);
        assert_eq!(error["error"], detail);
        assert_eq!(error["headers"]["x-request-id"], "req-quota-rejected");
        assert!(error["headers"].get("retry-after").is_none());
        assert_eq!(error["headers"]["retry-after-ms"], "777");
    }
}

#[tokio::test]
async fn initial_continuation_recovery_delivers_the_official_client_replay_signal() {
    let provider =
        ProviderError::responses_replay_required("scope_unavailable", UpstreamSendState::NotSent);
    let error = initial_error(EngineError::Provider(provider), Vec::new()).await;
    assert_eq!(error["type"], "error");
    assert_eq!(error["status"], 400);
    assert_eq!(error["error"]["code"], "previous_response_not_found");
    assert_eq!(error["error"]["type"], "invalid_request_error");
}

#[tokio::test]
async fn account_selection_errors_distinguish_quota_from_websocket_requirements() {
    use std::time::{SystemTime, UNIX_EPOCH};

    let reset = SystemTime::now() + Duration::from_secs(3600);
    let exhausted = ProviderError::new(
        ProviderErrorKind::AccountPoolQuotaExhausted,
        UpstreamSendState::NotSent,
    )
    .with_quota_reset_at(reset);
    let incompatible = ProviderError::new(
        ProviderErrorKind::NoEligibleAccount,
        UpstreamSendState::NotSent,
    )
    .with_client_visible_upstream_error(ClientVisibleUpstreamError::new(
        "This request requires an upstream WebSocket.",
        Some("websocket_account_unavailable".to_owned()),
        None,
    ));
    for (provider, status, kind, code) in [
        (exhausted, 429, "usage_limit_reached", "usage_limit_reached"),
        (
            incompatible,
            503,
            "server_error",
            "websocket_account_unavailable",
        ),
    ] {
        let error = initial_error(EngineError::Provider(provider), Vec::new()).await;
        assert_eq!(error["status"], status);
        assert_eq!(error["error"]["type"], kind);
        assert_eq!(error["error"]["code"], code);
        if status == 429 {
            assert_eq!(
                error["error"]["message"],
                "The usage limit has been reached."
            );
            assert_eq!(
                error["error"]["resets_at"],
                reset.duration_since(UNIX_EPOCH).unwrap().as_secs()
            );
            let seconds = error["error"]["resets_in_seconds"].as_u64().unwrap();
            assert!((1..=3600).contains(&seconds));
            assert_eq!(error["headers"]["retry-after"], seconds.to_string());
        } else {
            assert!(error["error"].get("resets_at").is_none());
            assert!(error["headers"].get("retry-after").is_none());
            assert_eq!(
                error["error"]["message"],
                "This request requires an upstream WebSocket."
            );
        }
    }
}
