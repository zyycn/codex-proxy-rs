//! Chat HTTP 夹具和共享执行、鉴权、插件及终结边界

use std::{
    io::Write as _,
    sync::{Arc, Mutex, atomic::Ordering},
    time::Duration,
};

use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
    response::Response,
};
use bytes::Bytes;
use futures::future::BoxFuture;
use gateway_core::{
    engine::{
        ModelRequestId,
        execution::{
            AuthenticatedClient, ClientAuthenticationError, ExecutionService,
            PreparedRootExecution, StartExecution, StartProviderExecution, StartedExecution,
        },
        middleware::{
            FrozenMiddlewarePlan, MiddlewareContext, MiddlewareError, MiddlewareNext,
            MiddlewarePlan, MiddlewareRequest, MiddlewareResponse,
        },
    },
    error::GatewayError,
    event::ProviderResponseHeader,
    operation::Operation,
    routing::{
        PublicModelId,
        extensions::{ExtensionSetId, ExtensionSetLease, ExtensionSetReference},
    },
};
use serde_json::{Value, json};
use tower::ServiceExt as _;

use super::{chat_request, completed, created};
use crate::data_plane::{
    api_router, authenticated_client, authenticated_client_for_provider_with_limit,
    middleware::{RequestMiddleware, ResponseFrameAction},
};

pub(super) const PATH: &str = "/v1/chat/completions";
const KEY: &str = "sk_chat_fixture";

use crate::support::generation::{Finish, Session};

#[derive(Clone, Debug)]
pub(super) struct Captured {
    pub body: Value,
    pub raw: Bytes,
    pub protocol: String,
    pub context: Value,
    pub endpoint: String,
}

pub(super) struct Execution {
    pub captured: Mutex<Option<Captured>>,
    pub client: AuthenticatedClient,
    pub middleware: Option<FrozenMiddlewarePlan>,
    session: Mutex<Option<Session>>,
}

impl Execution {
    pub fn new(session: Session) -> Self {
        Self {
            captured: Mutex::default(),
            client: authenticated_client(KEY),
            middleware: None,
            session: Mutex::new(Some(session)),
        }
    }
}

impl ExecutionService for Execution {
    fn authenticate(&self, key: &str) -> Result<AuthenticatedClient, ClientAuthenticationError> {
        if key == KEY {
            Ok(self.client.clone())
        } else {
            Err(ClientAuthenticationError::InvalidKey)
        }
    }
    fn public_models(&self, _: &AuthenticatedClient) -> Vec<PublicModelId> {
        Vec::new()
    }
    fn contains_public_model(&self, _: &AuthenticatedClient, _: &PublicModelId) -> bool {
        true
    }
    fn middleware_plan(&self, _: &PreparedRootExecution) -> Option<FrozenMiddlewarePlan> {
        self.middleware.clone()
    }
    fn start(
        &self,
        request: StartExecution,
    ) -> BoxFuture<'_, Result<StartedExecution, GatewayError>> {
        Box::pin(async move {
            let Operation::Generate(generation) = request.operation else {
                panic!("Chat must generate")
            };
            *self.captured.lock().unwrap() = Some(Captured {
                body: Value::Object(generation.protocol_payload().body().clone()),
                raw: generation
                    .protocol_payload()
                    .raw_json_body()
                    .unwrap()
                    .clone(),
                protocol: generation.protocol_payload().protocol().to_owned(),
                context: Value::Object(generation.protocol_payload().context().clone()),
                endpoint: request.metadata.endpoint,
            });
            Ok(StartedExecution {
                request_id: ModelRequestId::new("req_chat_fixture").unwrap(),
                created_at: std::time::SystemTime::now(),
                stream: request.metadata.stream,
                session: Box::new(self.session.lock().unwrap().take().expect("one request")),
            })
        })
    }
    fn start_provider_endpoint(
        &self,
        _: StartProviderExecution,
    ) -> BoxFuture<'_, Result<StartedExecution, GatewayError>> {
        Box::pin(async { panic!("Chat must use model execution") })
    }
}

pub(super) struct Fixture {
    pub router: axum::Router,
    pub execution: Arc<Execution>,
    pub trace: Arc<crate::support::generation::Trace>,
}

impl Fixture {
    pub async fn new(session: Session) -> Self {
        Self::with_execution(Execution::new(session)).await
    }
    pub async fn with_execution(execution: Execution) -> Self {
        let trace = execution
            .session
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .trace
            .clone();
        let execution = Arc::new(execution);
        Self {
            router: api_router(execution.clone()).await,
            execution,
            trace,
        }
    }
    pub async fn post(&self, body: Value) -> Response {
        self.router.clone().oneshot(request(body)).await.unwrap()
    }
    pub fn captured(&self) -> Captured {
        self.execution
            .captured
            .lock()
            .unwrap()
            .clone()
            .expect("started request")
    }
}

pub(super) fn request(body: Value) -> Request<Body> {
    Request::post(PATH)
        .header("authorization", format!("Bearer {KEY}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

pub(super) async fn json_body(response: Response) -> Value {
    serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap()
}

#[derive(Debug, Default)]
pub(super) struct InspectMiddleware {
    pub inner: RequestMiddleware,
    pub requests: Mutex<Vec<Value>>,
    pub update: Option<fn(&mut Value)>,
}

impl InspectMiddleware {
    pub fn frozen(self: &Arc<Self>) -> FrozenMiddlewarePlan {
        FrozenMiddlewarePlan::new(
            self.clone(),
            ExtensionSetReference::new(
                ExtensionSetId::new("chat-inspector".to_owned()).unwrap(),
                Arc::new(ReadyLease),
            ),
        )
    }
}

struct ReadyLease;
impl ExtensionSetLease for ReadyLease {
    fn is_ready(&self) -> bool {
        true
    }
}

impl MiddlewarePlan for InspectMiddleware {
    fn handle(
        &self,
        context: MiddlewareContext,
        mut request: MiddlewareRequest,
        next: MiddlewareNext,
    ) -> BoxFuture<'static, Result<MiddlewareResponse, MiddlewareError>> {
        let mut body: Value = serde_json::from_slice(request.body()).unwrap();
        self.requests.lock().unwrap().push(body.clone());
        if let Some(update) = self.update {
            update(&mut body);
            let headers = request.headers().to_vec();
            request = request
                .replace_parts(
                    "chat_completions".to_owned(),
                    headers,
                    Bytes::from(body.to_string()),
                    None,
                )
                .unwrap();
        }
        self.inner.handle(context, request, next)
    }
}

#[tokio::test]
async fn rejects_missing_authentication_before_decoding_or_execution() {
    let fixture = Fixture::new(Session::new(Vec::new())).await;
    for authorization in [None, Some("Bearer sk_invalid")] {
        let mut request = Request::post(PATH);
        if let Some(authorization) = authorization {
            request = request.header("authorization", authorization);
        }
        let response = fixture
            .router
            .clone()
            .oneshot(request.body(Body::from("broken json")).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
    assert!(fixture.execution.captured.lock().unwrap().is_none());
}

#[tokio::test]
async fn invalid_chat_envelopes_keep_distinct_errors_before_execution() {
    let fixture = Fixture::new(Session::new(Vec::new())).await;
    for (body, code) in [
        ("{", "invalid_json"),
        ("[", "invalid_json"),
        ("[]", "invalid_request_body"),
        ("null", "invalid_request_body"),
        ("{}", "missing_required_parameter"),
    ] {
        let mut request = request(chat_request(false));
        *request.body_mut() = Body::from(body);
        let response = fixture.router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(json_body(response).await["error"]["code"], code);
    }
    assert!(fixture.execution.captured.lock().unwrap().is_none());
}

#[tokio::test]
async fn request_middleware_sees_original_chat_and_preserves_the_endpoint() {
    let middleware = Arc::new(InspectMiddleware {
        inner: RequestMiddleware {
            expected_operation: Some(gateway_core::operation::OperationKind::Generate),
            ..RequestMiddleware::default()
        },
        update: Some(|body| {
            body["messages"][0]["content"] = json!("rewritten by request middleware");
        }),
        ..InspectMiddleware::default()
    });
    let mut execution = Execution::new(Session::new(vec![created(), completed("ok")]));
    execution.middleware = Some(middleware.frozen());
    let fixture = Fixture::with_execution(execution).await;
    let mut request = chat_request(false);
    request["stream_options"] = json!({"include_usage":true});
    request["messages"] = json!([
        {"role":"developer","content":"brief"},
        {"role":"system","content":null},
        {"role":"assistant","tool_calls":[]},
        {"role":"user","content":[{"type":"text","text":null},{"type":"text","text":"hello"}]},
        {"role":"tool","name":"notifications","namespace":"agent","content":"notice"}
    ]);
    let response = fixture.post(request.clone()).await;
    assert_eq!(response.status(), StatusCode::OK);
    let downstream = json_body(response).await;
    assert_eq!(downstream["object"], "chat.completion");
    let observed = middleware.requests.lock().unwrap();
    assert_eq!(observed.as_slice(), [request]);
    assert_eq!(
        middleware.inner.endpoints.lock().unwrap().as_slice(),
        [PATH]
    );
    let captured = fixture.captured();
    assert_eq!(
        serde_json::from_slice::<Value>(&captured.raw).unwrap(),
        captured.body
    );
    assert_eq!(captured.endpoint, PATH);
    assert_eq!(captured.protocol, "chat_completions");
    assert_eq!(
        captured.body["messages"][0]["content"],
        "rewritten by request middleware"
    );
    assert_eq!(fixture.trace.commits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn header_only_middleware_updates_the_decoded_session_context() {
    let middleware = Arc::new(RequestMiddleware {
        expected_operation: Some(gateway_core::operation::OperationKind::Generate),
        request_update: Some(|request| {
            let (protocol, mut headers, body) = request.clone().into_parts();
            headers.push(gateway_core::engine::middleware::MiddlewareHeader::new(
                "session-id",
                Bytes::from_static(b"rewritten-session"),
            ));
            request
                .replace_parts(protocol, headers, body, None)
                .unwrap()
        }),
        ..RequestMiddleware::default()
    });
    let mut execution = Execution::new(Session::new(vec![created(), completed("ok")]));
    execution.middleware = Some(middleware.frozen());
    let fixture = Fixture::with_execution(execution).await;
    let response = fixture.post(chat_request(false)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        fixture.captured().context["session_id"],
        "rewritten-session"
    );
}

#[tokio::test]
async fn dropping_chat_body_cancels_and_finalizes_the_original_execution() {
    let mut session = Session::new(vec![created()]);
    session.finish = Finish::Pending;
    let fixture = Fixture::new(session).await;
    let response = fixture.post(chat_request(true)).await;
    assert_eq!(response.status(), StatusCode::OK);
    drop(response);
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    assert!(fixture.trace.cancelled.load(Ordering::SeqCst));
    assert_eq!(fixture.trace.detached.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn gzip_and_headers_reuse_the_responses_ingress_contract() {
    let mut session = Session::new(vec![created(), completed("ok")]);
    session.response_headers = vec![
        ProviderResponseHeader::new("X-Models-ETag", Bytes::from_static(b"catalog")),
        ProviderResponseHeader::new("x-model-etag", Bytes::from_static(b"row")),
        ProviderResponseHeader::new("x-future-multi", Bytes::from_static(b"first")),
        ProviderResponseHeader::new("x-future-multi", Bytes::from_static(b"second")),
        ProviderResponseHeader::new("connection", Bytes::from_static(b"x-hop-only")),
        ProviderResponseHeader::new("x-hop-only", Bytes::from_static(b"removed")),
    ];
    let fixture = Fixture::new(session).await;
    let mut body = chat_request(false);
    body["opaque"] = json!({"extension":"保留"});
    let body = format!("  {body}\n");
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(body.as_bytes()).unwrap();
    let compressed = encoder.finish().unwrap();
    let request = Request::post(PATH)
        .header("authorization", format!("Bearer {KEY}"))
        .header("content-type", "application/json")
        .header("content-encoding", "gzip")
        .header("content-length", compressed.len())
        .header("session_id", "chat-session")
        .header("x-future-input", "first")
        .header("x-future-input", "second")
        .body(Body::from(compressed))
        .unwrap();
    let response = fixture.router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get_all("x-future-multi")
            .iter()
            .map(|value| value.to_str().unwrap())
            .collect::<Vec<_>>(),
        ["first", "second"]
    );
    assert_eq!(response.headers()["x-models-etag"], "catalog");
    assert_eq!(response.headers()["x-model-etag"], "row");
    assert!(!response.headers().contains_key("x-hop-only"));
    assert!(!response.headers().contains_key("content-encoding"));
    assert_eq!(
        json_body(response).await["choices"][0]["message"]["content"],
        "ok"
    );
    let captured = fixture.captured();
    assert_eq!(captured.raw, body);
    assert_eq!(captured.context["session_id"], "chat-session");
    let headers = captured.context["opaque_request_headers"]
        .as_array()
        .unwrap();
    assert_eq!(
        headers
            .iter()
            .filter(|header| header[0] == "x-future-input")
            .count(),
        2
    );
    assert!(!headers.iter().any(|header| matches!(
        header[0].as_str(),
        Some("content-encoding" | "content-length" | "authorization")
    )));
}

#[tokio::test]
async fn corrupt_or_oversized_compressed_chat_never_starts_execution() {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder
        .write_all(chat_request(false).to_string().as_bytes())
        .unwrap();
    let valid_compressed = encoder.finish().unwrap();
    for bytes in [b"broken gzip".to_vec(), valid_compressed] {
        let mut execution = Execution::new(Session::new(Vec::new()));
        execution.client = authenticated_client_for_provider_with_limit(KEY, "openai", 16);
        let fixture = Fixture::with_execution(execution).await;
        let request = Request::post(PATH)
            .header("authorization", format!("Bearer {KEY}"))
            .header("content-encoding", "gzip")
            .body(Body::from(bytes))
            .unwrap();
        let response = fixture.router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(fixture.execution.captured.lock().unwrap().is_none());
    }
}

#[tokio::test]
async fn response_middleware_must_preserve_chat_shape_and_identity() {
    for (matching_identity, raw_json) in
        [(true, false), (false, false), (true, true), (false, true)]
    {
        let replacement = json!({"id":if matching_identity {"chatcmpl_fixture"} else {"chatcmpl_other"},
            "object":"chat.completion","created":100,"model":"model-a",
            "choices":[{"index":0,"message":{"role":"assistant","content":"plugin text"},"finish_reason":"stop"}]});
        let middleware = Arc::new(
            RequestMiddleware {
                expected_operation: Some(gateway_core::operation::OperationKind::Generate),
                ..RequestMiddleware::default()
            }
            .with_response_actions(vec![ResponseFrameAction::Replace(Bytes::from(
                replacement.to_string(),
            ))]),
        );
        let mut execution = Execution::new(Session::new(if raw_json {
            vec![super::json_completed()]
        } else {
            vec![created(), completed("original")]
        }));
        execution.middleware = Some(middleware.frozen());
        let fixture = Fixture::with_execution(execution).await;
        let response = fixture.post(chat_request(false)).await;
        if matching_identity {
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                json_body(response).await["choices"][0]["message"]["content"],
                "plugin text"
            );
        } else {
            assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
            assert_eq!(
                json_body(response).await["error"]["code"],
                "middleware_failed"
            );
            assert_eq!(fixture.trace.commits.load(Ordering::SeqCst), 0);
        }
    }
}

#[tokio::test]
async fn commit_failure_does_not_deliver_buffered_or_first_terminal_chat_success() {
    for streaming in [false, true] {
        let mut session = Session::new(vec![created(), completed("not delivered")]);
        session.fail_commit = true;
        let fixture = Fixture::new(session).await;
        let response = fixture.post(chat_request(streaming)).await;
        assert!(response.status().is_server_error());
        let body = json_body(response).await;
        assert!(body.get("error").is_some());
        assert!(body.get("choices").is_none());
        assert!(fixture.trace.cancelled.load(Ordering::SeqCst));
    }
}

#[tokio::test]
async fn finalization_failure_never_leaks_success_finish_or_usage() {
    for already_started in [false, true] {
        let mut session = if already_started {
            Session::new(vec![created(), completed("")])
        } else {
            Session::new(Vec::new()).with_batch(vec![created(), completed("")])
        };
        session.finish = Finish::Error;
        let fixture = Fixture::new(session).await;
        let mut body = chat_request(true);
        body["stream_options"] = json!({"include_usage":true});
        let response = fixture.post(body).await;
        // 原会话已经接受 200 提交，后续终结错误只能作为流内错误交付
        assert_eq!(response.status(), StatusCode::OK);
        let (_, chunks) = super::delivery::sse_body(response).await;
        assert!(chunks.iter().any(|chunk| chunk.get("error").is_some()));
        assert!(
            !chunks
                .iter()
                .any(|chunk| chunk["choices"][0]["finish_reason"].is_string())
        );
        assert!(!chunks.iter().any(|chunk| chunk["choices"] == json!([])));
        assert!(fixture.trace.finalized.load(Ordering::SeqCst));
        assert_eq!(fixture.trace.commits.load(Ordering::SeqCst), 1);
        assert_eq!(fixture.trace.response_commit.status_code(), Some(200));
    }
}

#[tokio::test(start_paused = true)]
async fn error_after_admission_keepalive_uses_chat_error_encoding() {
    let mut session = Session::new(Vec::new());
    session.read_delay = Some(Duration::from_secs(31));
    session.finish = Finish::Error;
    let fixture = Fixture::new(session).await;
    let response = fixture.post(chat_request(true)).await;
    let (body, chunks) = super::delivery::sse_body(response).await;
    assert!(body.starts_with(": keep-alive\n\n"));
    assert!(chunks.iter().any(|chunk| chunk.get("error").is_some()));
    assert!(!body.contains("response.failed"));
    assert_eq!(fixture.trace.commits.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.trace.response_commit.status_code(), Some(200));
}

#[tokio::test]
async fn early_middleware_failure_is_recorded_at_ingress_without_a_reserved_model_id() {
    let middleware = Arc::new(
        RequestMiddleware {
            expected_operation: Some(gateway_core::operation::OperationKind::Generate),
            ..Default::default()
        }
        .with_json_short_circuit(Bytes::from_static(b"{}")),
    );
    let mut execution = Execution::new(Session::new(vec![created(), completed("OK")]));
    execution.middleware = Some(middleware.frozen());
    let execution = Arc::new(execution);
    let diagnostics = Arc::new(crate::support::RecordingDiagnostics::default());
    let admin = crate::admin::AdminTestFixture::new().await;
    let router = gateway_api::initialize(
        uuid::Uuid::nil(),
        gateway_api::ApiConfig {
            asset_directory: env!("CARGO_MANIFEST_DIR").into(),
            cors_allowed_origins: Vec::new(),
            request_timeout_seconds: None,
            request_id_header: "x-correlation-id".into(),
        },
        execution.clone(),
        admin.services,
        Vec::new(),
        Arc::new(crate::data_plane::EmptyWorkerHealth),
        Arc::new(crate::data_plane::TestLifecycle::default()),
        diagnostics.clone(),
    )
    .unwrap()
    .router();
    let mut request = request(chat_request(false));
    request
        .headers_mut()
        .insert("x-correlation-id", "ingress-short-circuit".parse().unwrap());
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert!(!response.headers().contains_key("x-gateway-request-id"));
    assert!(execution.captured.lock().unwrap().is_none());
    let failures = diagnostics.0.lock().unwrap();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].operation, "http_ingress");
    assert_eq!(
        failures[0].correlation_id.as_deref(),
        Some("ingress-short-circuit")
    );
}
