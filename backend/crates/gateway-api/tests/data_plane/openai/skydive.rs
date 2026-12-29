//! Skydive 语音通话入口的鉴权、UA 准入、请求解压上限与错误关联头交付测试

use std::io::Write;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::SystemTime;

use axum::{
    body::{Body, Bytes, to_bytes},
    http::{HeaderValue, Request, StatusCode, header::AUTHORIZATION},
};
use flate2::{Compression, write::GzEncoder};
use futures::future::BoxFuture;
use gateway_core::{
    engine::{
        CoordinatedEvent, EngineError, ModelRequestId,
        execution::{
            AuthenticatedClient, ClientAuthenticationError, ExecutionRequestMetadata,
            ExecutionService, ExecutionSession, PreparedRootExecution, StartExecution,
            StartProviderExecution, StartedExecution,
        },
        middleware::{FrozenMiddlewarePlan, MiddlewareMount},
    },
    error::{
        ClientVisibleUpstreamResponse, GatewayError, GatewayErrorKind, ProviderError,
        ProviderErrorKind,
    },
    event::{ProtocolWireEvent, ProviderEvent, ProviderResponseHeader},
    operation::{Operation, ProviderHttpMethod},
    routing::PublicModelId,
    upstream::UpstreamSendState,
};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::data_plane::{
    api_router, authenticated_client, authenticated_client_for_provider_with_limit,
    authenticated_client_with_codex_policy, middleware::RequestMiddleware,
};

const SKYDIVE_KEY: &str = "sk_skydive_test";
const REALTIME_SD_PATH: &str = "/v1/openai/realtime/sd";
const FEEDBACK_COMPLETE_PATH: &str =
    "/v1/openai/backend-api/conversation/voice/skydive/feedback/complete";
const TBO_PRIMARY_PATH: &str = "/v1/openai/backend-api/tbo/primary";
const WHAM_USAGE_PATH: &str = "/v1/openai/backend-api/wham/usage";
const AB_INITIALIZE_PATH: &str = "/v1/openai/ab/initialize";

#[derive(Clone)]
struct SkydiveCapture {
    client: AuthenticatedClient,
    captured: Arc<Mutex<Option<(Operation, ExecutionRequestMetadata)>>>,
    saw_extension_request: Arc<AtomicBool>,
    response_status: u16,
    response_body: Bytes,
    response_headers: Vec<ProviderResponseHeader>,
    failure: Arc<Mutex<Option<ProviderError>>>,
    middleware: Option<FrozenMiddlewarePlan>,
}

impl SkydiveCapture {
    fn new(client: AuthenticatedClient) -> Arc<Self> {
        Arc::new(Self {
            client,
            captured: Arc::default(),
            saw_extension_request: Arc::default(),
            response_status: 201,
            response_body: Bytes::from_static(b"v=0\r\na=answer\r\n"),
            response_headers: vec![ProviderResponseHeader::new(
                "content-type",
                Bytes::from_static(b"application/sdp"),
            )],
            failure: Arc::default(),
            middleware: None,
        })
    }

    fn take_captured(&self) -> Option<(Operation, ExecutionRequestMetadata)> {
        self.captured.lock().expect("capture lock").take()
    }
}

impl ExecutionService for SkydiveCapture {
    fn middleware_plan(&self, _: &PreparedRootExecution) -> Option<FrozenMiddlewarePlan> {
        self.middleware.clone()
    }

    fn start_prepared_provider_endpoint(
        &self,
        prepared: PreparedRootExecution,
        provider: gateway_core::routing::ProviderKind,
        upstream_model: Option<gateway_core::routing::UpstreamModelId>,
        operation: Operation,
        metadata: ExecutionRequestMetadata,
    ) -> BoxFuture<'_, Result<StartedExecution, GatewayError>> {
        self.saw_extension_request.store(
            prepared.extension_scope().request().is_some(),
            Ordering::Release,
        );
        self.start_provider_endpoint(StartProviderExecution {
            client: prepared.client().clone(),
            provider,
            upstream_model,
            operation,
            metadata,
        })
    }

    fn authenticate(
        &self,
        plaintext: &str,
    ) -> Result<AuthenticatedClient, ClientAuthenticationError> {
        if plaintext == SKYDIVE_KEY {
            Ok(self.client.clone())
        } else {
            Err(ClientAuthenticationError::InvalidKey)
        }
    }

    fn public_models(&self, _: &AuthenticatedClient) -> Vec<PublicModelId> {
        Vec::new()
    }

    fn contains_public_model(&self, _: &AuthenticatedClient, _: &PublicModelId) -> bool {
        false
    }

    fn start(&self, _: StartExecution) -> BoxFuture<'_, Result<StartedExecution, GatewayError>> {
        Box::pin(async {
            Err(GatewayError::new(
                GatewayErrorKind::Internal,
                "skydive test must not start a generation response",
            ))
        })
    }

    fn start_provider_endpoint(
        &self,
        request: StartProviderExecution,
    ) -> BoxFuture<'_, Result<StartedExecution, GatewayError>> {
        *self.captured.lock().expect("capture lock") = Some((request.operation, request.metadata));
        let status = self.response_status;
        let body = self.response_body.clone();
        let headers = self.response_headers.clone();
        let failure = self.failure.lock().expect("failure lock").take();
        Box::pin(async move {
            Ok(StartedExecution {
                request_id: ModelRequestId::new("req_skydive_test").expect("request id"),
                created_at: SystemTime::now(),
                stream: false,
                session: Box::new(RawHttpSession {
                    status,
                    body: Some(body),
                    headers,
                    failure,
                    finalized: AtomicBool::new(false),
                }),
            })
        })
    }
}

struct RawHttpSession {
    status: u16,
    body: Option<Bytes>,
    headers: Vec<ProviderResponseHeader>,
    failure: Option<ProviderError>,
    finalized: AtomicBool,
}

impl ExecutionSession for RawHttpSession {
    fn next_event(&mut self) -> BoxFuture<'_, Result<Option<CoordinatedEvent>, EngineError>> {
        Box::pin(async { unreachable!("Skydive HTTP adapter buffers single response") })
    }

    fn collect_uncommitted(&mut self) -> BoxFuture<'_, Result<Vec<ProviderEvent>, EngineError>> {
        if let Some(error) = self.failure.take() {
            return Box::pin(async move { Err(EngineError::Provider(error)) });
        }
        let body = self.body.take().expect("single raw HTTP body");
        Box::pin(async move {
            Ok(vec![ProviderEvent::wire(
                ProtocolWireEvent::raw_http_body("openai", body).expect("wire body"),
            )])
        })
    }

    fn response_headers(&self) -> &[ProviderResponseHeader] {
        &self.headers
    }

    fn response_status_code(&self) -> Option<u16> {
        Some(self.status)
    }

    fn commit_downstream(&mut self, _: Option<u16>) -> BoxFuture<'_, Result<(), EngineError>> {
        Box::pin(async move {
            self.finalized.store(true, Ordering::Release);
            Ok(())
        })
    }

    fn is_finalized(&self) -> bool {
        self.finalized.load(Ordering::Acquire)
    }

    fn record_client_status(&mut self, _: u16) -> BoxFuture<'_, Result<(), EngineError>> {
        Box::pin(async { Ok(()) })
    }

    fn cancel(&self) {
        self.finalized.store(true, Ordering::Release);
    }

    fn detach_finalize(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async move { self.cancel() })
    }
}

#[tokio::test]
async fn skydive_routes_require_bearer_key_and_scope_skydive_user_agent_admission() {
    let gated_client =
        authenticated_client_with_codex_policy(SKYDIVE_KEY, true, Some("0.2.0"), None);
    let capture = SkydiveCapture::new(gated_client);
    let router = api_router(capture.clone()).await;

    for path in [REALTIME_SD_PATH, FEEDBACK_COMPLETE_PATH] {
        let unauthenticated = router
            .clone()
            .oneshot(
                Request::post(path)
                    .body(Body::from("v=0"))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(unauthenticated.status(), StatusCode::UNAUTHORIZED);

        let unknown_ua = router
            .clone()
            .oneshot(
                Request::post(path)
                    .header(AUTHORIZATION, format!("Bearer {SKYDIVE_KEY}"))
                    .header("user-agent", "curl/8.7.1")
                    .body(Body::from("v=0"))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(unknown_ua.status(), StatusCode::FORBIDDEN);
        let err: Value = serde_json::from_slice(
            &to_bytes(unknown_ua.into_body(), 4096)
                .await
                .expect("error body"),
        )
        .expect("error JSON");
        assert_eq!(err["error"]["code"], "codex_client_required");

        let skydive_ua = router
            .clone()
            .oneshot(
                Request::post(path)
                    .header(AUTHORIZATION, format!("Bearer {SKYDIVE_KEY}"))
                    .header(
                        "user-agent",
                        "Skydive/26.1222_rc1+build.1002638 CFNetwork/3860.400.51 Darwin/25.3.0",
                    )
                    .body(Body::from("{}"))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(skydive_ua.status(), StatusCode::CREATED);
    }

    // Skydive UA 不能放宽非 Skydive 的 OpenAI 专属端点或绕过已识别 Codex 客户端的最低版本限制
    let live_with_skydive_ua = router
        .clone()
        .oneshot(
            Request::post("/v1/live")
                .header(AUTHORIZATION, format!("Bearer {SKYDIVE_KEY}"))
                .header("user-agent", "Skydive/26.1222_rc1")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"sdp":"v=0"}"#))
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(live_with_skydive_ua.status(), StatusCode::FORBIDDEN);

    let outdated_desktop_with_skydive_token = router
        .oneshot(
            Request::post(REALTIME_SD_PATH)
                .header(AUTHORIZATION, format!("Bearer {SKYDIVE_KEY}"))
                .header(
                    "user-agent",
                    "Codex Desktop/0.1.0 (Codex Desktop; 0.1.0) Skydive/26.1222.1002638",
                )
                .body(Body::from("v=0"))
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(
        outdated_desktop_with_skydive_token.status(),
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn skydive_decompresses_request_bodies_uses_snapshot_limit_and_filters_private_headers() {
    let limited_client = authenticated_client_for_provider_with_limit(SKYDIVE_KEY, "openai", 4096);
    let capture = SkydiveCapture::new(limited_client);
    let router = api_router(capture.clone()).await;

    let raw_sdp = b"v=0\r\no=- 42 2 IN IP4 127.0.0.1\r\ns=skydive\r\n";
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(raw_sdp).expect("gzip write");
    let compressed = encoder.finish().expect("gzip finish");

    let response = router
        .clone()
        .oneshot(
            Request::post(format!(
                "{REALTIME_SD_PATH}?model=gpt-4o-realtime-preview&voice=marin&custom=keep"
            ))
            .header(AUTHORIZATION, format!("Bearer {SKYDIVE_KEY}"))
            .header("x-openai-authorization", "Bearer downstream-secret")
            .header("cookie", "downstream_session=1")
            .header("chatgpt-account-id", "foreign-account")
            .header("openai-organization", "foreign-org")
            .header("content-encoding", "gzip")
            .header("content-type", "application/sdp")
            .header("voice-session-id", "voice-call-1")
            .header("x-test-multi", "one")
            .header(
                "x-test-multi",
                HeaderValue::from_bytes(b"\x80two").expect("header value"),
            )
            .header("connection", "x-hop-private")
            .header("x-hop-private", "drop-me")
            .body(Body::from(compressed))
            .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::CREATED);

    let (Operation::ProviderHttp(http), metadata) =
        capture.take_captured().expect("captured ProviderHttp")
    else {
        panic!("expected ProviderHttp");
    };
    assert_eq!(http.endpoint(), "skydive-realtime-sd");
    assert_eq!(http.method(), ProviderHttpMethod::Post);
    assert_eq!(
        http.query(),
        Some("model=gpt-4o-realtime-preview&voice=marin&custom=keep")
    );
    assert_eq!(http.payload().body().as_ref(), raw_sdp);
    assert_eq!(metadata.endpoint, REALTIME_SD_PATH);
    for forbidden in [
        "authorization",
        "x-openai-authorization",
        "cookie",
        "chatgpt-account-id",
        "openai-organization",
        "content-encoding",
        "connection",
        "x-hop-private",
    ] {
        assert!(
            http.headers().iter().all(|h| h.name() != forbidden),
            "leaked header {forbidden}"
        );
    }
    let multi: Vec<_> = http
        .headers()
        .iter()
        .filter(|h| h.name() == "x-test-multi")
        .map(|h| h.value().as_ref())
        .collect();
    assert_eq!(multi, [b"one".as_slice(), b"\x80two".as_slice()]);
    assert!(
        gateway_protocol::request::is_client_credential_header("x-openai-authorization"),
        "shared credential filter must strip x-openai-authorization on all data-plane routes"
    );

    // 请求读取与解压输出统一沿用快照 responses_max_decompressed_body_bytes（此处冻结为 4096 字节）
    let mut bomb_encoder = GzEncoder::new(Vec::new(), Compression::fast());
    bomb_encoder
        .write_all(&vec![b'a'; 4097])
        .expect("gzip write");
    let oversized_gzip = bomb_encoder.finish().expect("gzip finish");
    let too_large = router
        .clone()
        .oneshot(
            Request::post(FEEDBACK_COMPLETE_PATH)
                .header(AUTHORIZATION, format!("Bearer {SKYDIVE_KEY}"))
                .header("content-encoding", "gzip")
                .header("content-type", "application/json")
                .body(Body::from(oversized_gzip))
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(too_large.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert!(capture.take_captured().is_none());

    let raw_too_large = router
        .oneshot(
            Request::post(REALTIME_SD_PATH)
                .header(AUTHORIZATION, format!("Bearer {SKYDIVE_KEY}"))
                .header("content-type", "application/sdp")
                .body(Body::from(vec![b'v'; 4097]))
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(raw_too_large.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert!(capture.take_captured().is_none());
}

#[tokio::test]
async fn skydive_preserves_sdp_headers_204_empty_response_error_request_ids_and_skips_request_stage()
 {
    let request_stage = Arc::new(RequestMiddleware {
        mount: Some(MiddlewareMount::Request),
        short_circuit_json: Some(Bytes::from_static(b"{\"blocked\":true}")),
        ..RequestMiddleware::default()
    });
    let middleware = request_stage.frozen();
    let sdp_capture = Arc::new(SkydiveCapture {
        client: authenticated_client(SKYDIVE_KEY),
        captured: Arc::default(),
        saw_extension_request: Arc::default(),
        response_status: 201,
        response_body: Bytes::from_static(b"v=0\r\na=fingerprint:sha-256 AA\r\n"),
        response_headers: vec![
            ProviderResponseHeader::new("content-type", Bytes::from_static(b"application/sdp")),
            ProviderResponseHeader::new(
                "openai-cache-expires-at",
                Bytes::from_static(b"1798761600"),
            ),
            ProviderResponseHeader::new("set-cookie", Bytes::from_static(b"__cf_bm=secret")),
            ProviderResponseHeader::new("openai-organization", Bytes::from_static(b"org-secret")),
        ],
        failure: Arc::default(),
        middleware: Some(middleware.clone()),
    });
    let sdp_response = api_router(sdp_capture.clone())
        .await
        .oneshot(
            Request::post(REALTIME_SD_PATH)
                .header(AUTHORIZATION, format!("Bearer {SKYDIVE_KEY}"))
                .header("content-type", "application/sdp")
                .body(Body::from("v=0\r\n"))
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(sdp_response.status(), StatusCode::CREATED);
    assert!(
        sdp_capture.saw_extension_request.load(Ordering::Acquire),
        "Skydive ingress must attach outer HTTP ExtensionCallScope so Attempt/Outbound plugins receive call_context.request"
    );
    assert_eq!(sdp_response.headers()["content-type"], "application/sdp");
    assert_eq!(
        sdp_response.headers()["openai-cache-expires-at"],
        "1798761600"
    );
    assert_eq!(
        sdp_response.headers()["x-gateway-request-id"],
        "req_skydive_test"
    );
    assert!(!sdp_response.headers().contains_key("set-cookie"));
    assert!(!sdp_response.headers().contains_key("openai-organization"));
    assert_eq!(
        to_bytes(sdp_response.into_body(), 4096)
            .await
            .expect("body"),
        b"v=0\r\na=fingerprint:sha-256 AA\r\n".as_slice()
    );

    let feedback_capture = Arc::new(SkydiveCapture {
        client: authenticated_client(SKYDIVE_KEY),
        captured: Arc::default(),
        saw_extension_request: Arc::default(),
        response_status: 204,
        response_body: Bytes::new(),
        response_headers: Vec::new(),
        failure: Arc::default(),
        middleware: Some(middleware.clone()),
    });
    let feedback_response = api_router(feedback_capture)
        .await
        .oneshot(
            Request::post(FEEDBACK_COMPLETE_PATH)
                .header(AUTHORIZATION, format!("Bearer {SKYDIVE_KEY}"))
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"conversation_id":"conv_1","rating":"thumbs_up"}).to_string(),
                ))
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(feedback_response.status(), StatusCode::NO_CONTENT);
    assert!(!feedback_response.headers().contains_key("content-type"));
    assert!(
        to_bytes(feedback_response.into_body(), 4096)
            .await
            .expect("body")
            .is_empty()
    );

    // 上游返回 409 等错误时，出口同样必须补齐 x-gateway-request-id 与 x-request-id
    let conflict_error =
        ProviderError::new(ProviderErrorKind::InvalidRequest, UpstreamSendState::Sent)
            .with_status(409)
            .with_retry_prohibited()
            .with_client_visible_upstream_response(ClientVisibleUpstreamResponse::new(
                409,
                Some(b"application/json".to_vec()),
                Bytes::from_static(b"{\"detail\":\"call_conflict\"}"),
            ));
    let conflict_capture = Arc::new(SkydiveCapture {
        client: authenticated_client(SKYDIVE_KEY),
        captured: Arc::default(),
        saw_extension_request: Arc::default(),
        response_status: 409,
        response_body: Bytes::new(),
        response_headers: Vec::new(),
        failure: Arc::new(Mutex::new(Some(conflict_error))),
        middleware: Some(middleware),
    });
    let conflict_response = api_router(conflict_capture)
        .await
        .oneshot(
            Request::post(REALTIME_SD_PATH)
                .header(AUTHORIZATION, format!("Bearer {SKYDIVE_KEY}"))
                .header("content-type", "application/sdp")
                .body(Body::from("v=0\r\n"))
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(conflict_response.status(), StatusCode::CONFLICT);
    assert_eq!(
        conflict_response.headers()["x-gateway-request-id"],
        "req_skydive_test"
    );
    assert_eq!(
        conflict_response.headers()["x-request-id"],
        "req_skydive_test"
    );
    assert!(
        request_stage
            .endpoints
            .lock()
            .expect("endpoints lock")
            .is_empty()
    );
}

#[tokio::test]
async fn skydive_companion_routes_enforce_get_and_statsig_auth_and_json_object_contracts() {
    let capture = Arc::new(SkydiveCapture {
        client: authenticated_client_with_codex_policy(SKYDIVE_KEY, true, None, None),
        captured: Arc::default(),
        saw_extension_request: Arc::default(),
        response_status: 200,
        response_body: Bytes::from_static(b"{\"ok\":true}"),
        response_headers: vec![ProviderResponseHeader::new(
            "content-type",
            Bytes::from_static(b"application/json"),
        )],
        failure: Arc::default(),
        middleware: None,
    });
    let router = api_router(capture.clone()).await;

    for (path, expected_endpoint) in [
        (TBO_PRIMARY_PATH, "skydive-tbo-primary"),
        (WHAM_USAGE_PATH, "skydive-wham-usage"),
    ] {
        let head_resp = router
            .clone()
            .oneshot(
                Request::head(path)
                    .header(AUTHORIZATION, format!("Bearer {SKYDIVE_KEY}"))
                    .header("user-agent", "Skydive/26.1222_rc1.1002638")
                    .body(Body::empty())
                    .expect("head request"),
            )
            .await
            .expect("head response");
        assert_eq!(head_resp.status(), StatusCode::METHOD_NOT_ALLOWED);

        let body_on_get = router
            .clone()
            .oneshot(
                Request::get(path)
                    .header(AUTHORIZATION, format!("Bearer {SKYDIVE_KEY}"))
                    .header("user-agent", "Skydive/26.1222_rc1.1002638")
                    .body(Body::from("{}"))
                    .expect("get with body request"),
            )
            .await
            .expect("get with body response");
        assert_eq!(body_on_get.status(), StatusCode::BAD_REQUEST);

        let statsig_header_on_get = router
            .clone()
            .oneshot(
                Request::get(path)
                    .header("x-openai-authorization", format!("Bearer {SKYDIVE_KEY}"))
                    .header("user-agent", "Skydive/26.1222_rc1.1002638")
                    .body(Body::empty())
                    .expect("statsig header on get request"),
            )
            .await
            .expect("statsig header on get response");
        assert_eq!(statsig_header_on_get.status(), StatusCode::UNAUTHORIZED);

        let ok = router
            .clone()
            .oneshot(
                Request::get(format!("{path}?platform=ios"))
                    .header(AUTHORIZATION, format!("Bearer {SKYDIVE_KEY}"))
                    .header("user-agent", "Skydive/26.1222_rc1.1002638")
                    .body(Body::empty())
                    .expect("get ok request"),
            )
            .await
            .expect("get ok response");
        assert_eq!(ok.status(), StatusCode::OK);
        let (Operation::ProviderHttp(http), _) =
            capture.take_captured().expect("captured operation")
        else {
            panic!("expected ProviderHttp");
        };
        assert_eq!(http.endpoint(), expected_endpoint);
        assert_eq!(http.method(), ProviderHttpMethod::Get);
        assert_eq!(http.query(), Some("platform=ios"));
        assert!(http.payload().body().is_empty());
    }

    // ab/initialize 支持单独携带 X-OpenAI-Authorization，拒绝与 Authorization 不一致的双重凭据及非法/非对象 JSON
    let bearer = format!("Bearer {SKYDIVE_KEY}");
    let statsig = "x-openai-authorization";
    for (first, second, value) in [
        ("authorization", statsig, "Bearer sk_different_key"),
        (statsig, "authorization", SKYDIVE_KEY),
        ("authorization", "authorization", "Bearer sk_different_key"),
        (statsig, statsig, "Bearer sk_different_key"),
        (statsig, statsig, "Bearer "),
    ] {
        let response = router
            .clone()
            .oneshot(
                Request::post(AB_INITIALIZE_PATH)
                    .header(first, &bearer)
                    .header(second, value)
                    .header("user-agent", "Skydive/26.1222_rc1.1002638")
                    .body(Body::from("{}"))
                    .expect("conflicting headers request"),
            )
            .await
            .expect("conflicting headers response");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    // 同值的重复凭据可以通过认证，正文仍按 JSON 对象规则检查
    let malformed_json = router
        .clone()
        .oneshot(
            Request::post(AB_INITIALIZE_PATH)
                .header(AUTHORIZATION, &bearer)
                .header(statsig, &bearer)
                .header(statsig, &bearer)
                .header("user-agent", "Skydive/26.1222_rc1.1002638")
                .body(Body::from("{\"user\":"))
                .expect("malformed json request"),
        )
        .await
        .expect("malformed json response");
    assert_eq!(malformed_json.status(), StatusCode::BAD_REQUEST);
    let malformed_body: serde_json::Value = serde_json::from_slice(
        &to_bytes(malformed_json.into_body(), 4096)
            .await
            .expect("malformed body"),
    )
    .expect("malformed error json");
    assert_eq!(malformed_body["error"]["code"], "invalid_json");

    let non_object = router
        .clone()
        .oneshot(
            Request::post(AB_INITIALIZE_PATH)
                .header("x-openai-authorization", format!("Bearer {SKYDIVE_KEY}"))
                .header("user-agent", "Skydive/26.1222_rc1.1002638")
                .body(Body::from("[1,2,3]"))
                .expect("non object request"),
        )
        .await
        .expect("non object response");
    assert_eq!(non_object.status(), StatusCode::BAD_REQUEST);
    let non_object_body: serde_json::Value = serde_json::from_slice(
        &to_bytes(non_object.into_body(), 4096)
            .await
            .expect("non object body"),
    )
    .expect("non object error json");
    assert_eq!(non_object_body["error"]["code"], "invalid_request_body");

    let statsig_ok = router
        .oneshot(
            Request::post(AB_INITIALIZE_PATH)
                .header("x-openai-authorization", format!("Bearer {SKYDIVE_KEY}"))
                .header("user-agent", "Skydive/26.1222_rc1.1002638")
                .header("statsig-api-key", "client-statsig-sdk-key")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"user":{"appVersion":"26.1222"},"hash":"djb2"}).to_string(),
                ))
                .expect("statsig ok request"),
        )
        .await
        .expect("statsig ok response");
    assert_eq!(statsig_ok.status(), StatusCode::OK);
    let (Operation::ProviderHttp(http), _) = capture.take_captured().expect("captured statsig")
    else {
        panic!("expected ProviderHttp");
    };
    assert_eq!(http.endpoint(), "skydive-ab-initialize");
    assert!(
        http.headers()
            .iter()
            .any(|h| h.name() == "statsig-api-key"
                && h.value().as_ref() == b"client-statsig-sdk-key")
    );
    assert!(
        http.headers()
            .iter()
            .all(|h| h.name() != "x-openai-authorization")
    );
}
