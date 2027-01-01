//! HTTP 动态端点的双向流、交付边界与取消

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime},
};

use axum::{
    body::{Body, Bytes, to_bytes},
    http::{Method, Request, StatusCode, header},
    response::Response,
};
use futures::{StreamExt as _, channel::mpsc, future::BoxFuture, stream::BoxStream};
use gateway_core::{
    engine::{
        CommitRequirement, CoordinatedEvent, EngineError, ModelRequestId,
        execution::{
            AuthenticatedClient, ClientAuthenticationError, ClientTransport, ExecutionService,
            ExecutionSession, StartExecution, StartProviderExecution, StartedExecution,
        },
    },
    error::GatewayError,
    event::{GatewayEvent, ProtocolWireEvent, ProviderEvent, ProviderResponseHeader, ResponseMeta},
    operation::{HttpUploadError, Operation},
    routing::{EndpointAccount, ProviderEndpoint, PublicModelId},
};
use tokio::{sync::Notify, time::timeout};
use tower::ServiceExt as _;

const KEY: &str = "endpoint-http-key";
const PATH: &str = "/jobs/{id}";
const WAIT: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Trace {
    starts: AtomicUsize,
    commits: AtomicUsize,
    cancelled: AtomicUsize,
    finalized: AtomicUsize,
    waiting: Notify,
    closed: Notify,
}

struct Execution {
    client: AuthenticatedClient,
    trace: Arc<Trace>,
    status: u16,
}

impl ExecutionService for Execution {
    fn has_endpoint(&self, method: &str, path: &str, websocket: bool) -> bool {
        self.client
            .snapshot()
            .endpoints()
            .unwrap()
            .contains(method, path, websocket)
    }
    fn authenticate(&self, key: &str) -> Result<AuthenticatedClient, ClientAuthenticationError> {
        (key == KEY)
            .then(|| self.client.clone())
            .ok_or(ClientAuthenticationError::InvalidKey)
    }
    fn public_models(&self, _: &AuthenticatedClient) -> Vec<PublicModelId> {
        vec![]
    }
    fn contains_public_model(&self, _: &AuthenticatedClient, _: &PublicModelId) -> bool {
        false
    }
    fn start(&self, _: StartExecution) -> BoxFuture<'_, Result<StartedExecution, GatewayError>> {
        panic!("unexpected model execution")
    }
    fn start_provider_endpoint(
        &self,
        request: StartProviderExecution,
    ) -> BoxFuture<'_, Result<StartedExecution, GatewayError>> {
        Box::pin(async move {
            self.trace.starts.fetch_add(1, Ordering::SeqCst);
            assert_eq!(request.provider.as_str(), "p-echo");
            assert_eq!(request.metadata.endpoint, PATH);
            assert_eq!(request.metadata.transport, ClientTransport::HttpJson);
            assert!(request.metadata.stream);
            let Operation::ProviderHttp(http) = request.operation else {
                panic!("expected HTTP")
            };
            let matched = http.matched_endpoint().unwrap();
            assert_eq!(matched.endpoint.operation, "jobs.run");
            assert_eq!(matched.path, "/jobs/42");
            assert_eq!(matched.parameters["id"], "42");
            assert_eq!(matched.upstream_model, request.upstream_model);
            if matched.endpoint.model.is_some() {
                assert_eq!(request.upstream_model.unwrap().as_str(), "echo-upstream");
            }
            assert_eq!(http.query(), Some("mode=raw&mode=%2F"));
            assert!(http.headers().iter().all(|header| !matches!(
                header.name(),
                "authorization" | "connection" | "x-hop" | "host" | "content-length" | "x-api-key"
            )));
            assert_eq!(
                http.headers()
                    .iter()
                    .filter(|field| field.name() == "x-job")
                    .map(|field| field.value().as_ref())
                    .collect::<Vec<_>>(),
                [b"x", b"y"]
            );
            let upload = http.payload().upload().map_or_else(
                || futures::stream::empty().boxed(),
                |upload| upload.take().unwrap(),
            );
            Ok(StartedExecution {
                request_id: ModelRequestId::new("req_jobs").unwrap(),
                created_at: SystemTime::now(),
                stream: true,
                session: Box::new(Session {
                    trace: self.trace.clone(),
                    status: self.status,
                    upload,
                    head: false,
                    completed: false,
                    finalized: false,
                }),
            })
        })
    }
}

struct Session {
    trace: Arc<Trace>,
    status: u16,
    upload: BoxStream<'static, Result<Bytes, HttpUploadError>>,
    head: bool,
    completed: bool,
    finalized: bool,
}

impl ExecutionSession for Session {
    fn next_event(&mut self) -> BoxFuture<'_, Result<Option<CoordinatedEvent>, EngineError>> {
        Box::pin(async move {
            let meta = ResponseMeta::for_provider_endpoint("jobs");
            if !self.head {
                self.trace.waiting.notify_one();
                // 客户端在插入首个响应头之前断开
                if self.status == 0 {
                    return std::future::pending().await;
                }
                self.head = true;
                let headers = [
                    ("content-type", "application/x-jobs"),
                    ("connection", "X-Hop"),
                    ("x-hop", "removed"),
                    ("content-length", "99"),
                    ("x-app", "first"),
                    ("x-app", "second"),
                    ("location", "/jobs/42"),
                ]
                .into_iter()
                .map(|(name, value)| {
                    ProviderResponseHeader::new(name, Bytes::from_static(value.as_bytes()))
                })
                .collect();
                return Ok(Some(CoordinatedEvent::single(
                    ProviderEvent::canonical(GatewayEvent::Started(meta))
                        .with_endpoint_head(self.status, headers),
                    CommitRequirement::CommitBeforeDelivery,
                )));
            }
            assert_eq!(self.trace.commits.load(Ordering::SeqCst), 1);
            let event = if self.completed {
                self.finalized = true;
                self.trace.finalized.fetch_add(1, Ordering::SeqCst);
                return Ok(None);
            } else if let Some(input) = self.upload.next().await {
                ProviderEvent::wire(
                    ProtocolWireEvent::raw_http_body(
                        "provider-http",
                        input.map_err(|_| EngineError::InvalidDeliveryState)?,
                    )
                    .unwrap(),
                )
            } else {
                self.completed = true;
                ProviderEvent::canonical(GatewayEvent::Completed(meta))
            };
            Ok(Some(CoordinatedEvent::single(
                event,
                CommitRequirement::AlreadyCommitted,
            )))
        })
    }
    fn collect_uncommitted(&mut self) -> BoxFuture<'_, Result<Vec<ProviderEvent>, EngineError>> {
        panic!("endpoint must not aggregate the response")
    }
    fn response_headers(&self) -> &[ProviderResponseHeader] {
        &[]
    }
    fn commit_downstream(&mut self, status: Option<u16>) -> BoxFuture<'_, Result<(), EngineError>> {
        assert_eq!(status, Some(self.status));
        self.trace.commits.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    }
    fn record_client_status(&mut self, _: u16) -> BoxFuture<'_, Result<(), EngineError>> {
        Box::pin(async { Ok(()) })
    }
    fn is_finalized(&self) -> bool {
        self.finalized
    }
    fn cancel(&self) {
        self.trace.cancelled.fetch_add(1, Ordering::SeqCst);
    }
    fn detach_finalize(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            self.trace.finalized.fetch_add(1, Ordering::SeqCst);
            self.trace.closed.notify_one();
        })
    }
}

async fn fixture(
    method: Method,
    path: &str,
    status: u16,
    model: Option<&str>,
) -> (axum::Router, Arc<Trace>) {
    let trace = Arc::new(Trace::default());
    let client = super::endpoint_client(
        KEY,
        ProviderEndpoint {
            method: method.to_string(),
            path: path.into(),
            operation: "jobs.run".into(),
            model: model.map(str::to_owned),
            account: EndpointAccount::None,
            websocket: false,
        },
    );
    let router = crate::data_plane::api_router(Arc::new(Execution {
        client,
        trace: trace.clone(),
        status,
    }))
    .await;
    (router, trace)
}

fn request(method: Method, body: Body) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri("/jobs/42?mode=raw&mode=%2F")
        .header(header::AUTHORIZATION, format!("Bearer {KEY}"))
        .header("x-api-key", "ignored-by-bearer-entry")
        .header(header::CONNECTION, "X-Hop")
        .header("x-hop", "removed")
        .header("x-job", "x")
        .header("x-job", "y")
        .body(body)
        .unwrap()
}

async fn send(router: axum::Router, request: Request<Body>) -> Response {
    timeout(WAIT, router.oneshot(request))
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn response_headers_and_binary_chunks_arrive_before_upload_eof() {
    let (router, trace) = fixture(Method::PATCH, PATH, 409, None).await;
    let (tx, rx) = mpsc::unbounded::<std::io::Result<Bytes>>();
    let response = send(router, request(Method::PATCH, Body::from_stream(rx))).await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let headers = response.headers();
    assert_eq!(headers["content-type"], "application/x-jobs");
    assert_eq!(headers["location"], "/jobs/42");
    assert_eq!(headers["x-gateway-request-id"], "req_jobs");
    assert_eq!(
        headers.get_all("x-app").iter().collect::<Vec<_>>(),
        ["first", "second"]
    );
    for name in ["content-length", "connection", "x-hop"] {
        assert!(!headers.contains_key(name));
    }
    let mut body = response.into_body().into_data_stream();
    for bytes in [Bytes::from_static(b"\0\xff"), Bytes::from(vec![0x80; 8193])] {
        tx.unbounded_send(Ok(bytes.clone())).unwrap();
        assert_eq!(
            timeout(WAIT, body.next()).await.unwrap().unwrap().unwrap(),
            bytes
        );
    }
    drop(tx);
    assert!(timeout(WAIT, body.next()).await.unwrap().is_none());
    assert_eq!(trace.starts.load(Ordering::SeqCst), 1);
    assert_eq!(trace.cancelled.load(Ordering::SeqCst), 0);
    assert_eq!(trace.finalized.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn disconnect_before_and_after_headers_releases_pending_upload_once() {
    for status in [0, 200] {
        let (router, trace) = fixture(Method::PATCH, PATH, status, None).await;
        let (tx, rx) = mpsc::unbounded::<std::io::Result<Bytes>>();
        let call = tokio::spawn(router.oneshot(request(Method::PATCH, Body::from_stream(rx))));
        timeout(WAIT, trace.waiting.notified()).await.unwrap();
        if status == 0 {
            call.abort();
            assert!(call.await.unwrap_err().is_cancelled());
        } else {
            let response = call.await.unwrap().unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            drop(response);
        }
        timeout(WAIT, trace.closed.notified()).await.unwrap();
        assert!(tx.is_closed());
        assert_eq!(trace.starts.load(Ordering::SeqCst), 1);
        assert_eq!(trace.cancelled.load(Ordering::SeqCst), 1);
        assert_eq!(trace.finalized.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn model_routing_requires_unambiguous_json_and_preserves_original_bytes() {
    let (router, trace) = fixture(Method::POST, PATH, 200, Some("$model")).await;
    for body in [
        r#"{"model":"p-echo/render","model":"p-echo/render"}"#,
        "{}",
        r#"["p-echo/render"]"#,
        r#"{"model":3}"#,
    ] {
        let response = send(router.clone(), request(Method::POST, Body::from(body))).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    let invalid = request(Method::POST, Body::from(r#"{"model":"p-other/render"}"#));
    assert_eq!(
        send(router.clone(), invalid).await.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(trace.starts.load(Ordering::SeqCst), 0);
    let body = r#" { "model": "p-echo/render", "x":9007199254740993 }"#;
    let response = send(router, request(Method::POST, Body::from(body))).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(to_bytes(response.into_body(), 1024).await.unwrap(), body);
    assert_eq!(trace.finalized.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn fixed_routes_keep_priority_and_unauthenticated_uploads_are_not_read() {
    let (router, trace) = fixture(Method::GET, "/v1/models", 200, None).await;
    let models = Request::get("/v1/models")
        .header(header::AUTHORIZATION, format!("Bearer {KEY}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(router.clone(), models).await.status(), StatusCode::OK);
    let other = Request::get("/v1/absent").body(Body::empty()).unwrap();
    assert_eq!(send(router, other).await.status(), StatusCode::NOT_FOUND);
    assert_eq!(trace.starts.load(Ordering::SeqCst), 0);
    let (router, trace) = fixture(Method::POST, PATH, 200, Some("$model")).await;
    let pending = Body::from_stream(futures::stream::pending::<std::io::Result<Bytes>>());
    let unauthorized = Request::post("/jobs/42").body(pending).unwrap();
    assert_eq!(
        send(router, unauthorized).await.status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(trace.starts.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn responses_without_a_body_reach_settlement() {
    for (method, status) in [(Method::HEAD, 200), (Method::DELETE, 204)] {
        let (router, trace) = fixture(method.clone(), PATH, status, None).await;
        let response = send(router, request(method, Body::empty())).await;
        assert_eq!(response.status().as_u16(), status);
        assert_eq!(trace.finalized.load(Ordering::SeqCst), 1);
        assert_eq!(trace.cancelled.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn invalid_http_head_is_rejected_before_commit_without_replay() {
    let (router, trace) = fixture(Method::GET, PATH, 101, None).await;
    let response = send(router, request(Method::GET, Body::empty())).await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(trace.starts.load(Ordering::SeqCst), 1);
    assert_eq!(trace.commits.load(Ordering::SeqCst), 0);
    assert_eq!(trace.cancelled.load(Ordering::SeqCst), 1);
    assert_eq!(trace.finalized.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn upload_limit_applies_before_dispatch_and_across_streamed_chunks() {
    let (router, trace) = fixture(Method::POST, PATH, 200, None).await;
    let oversized = Body::from(vec![0; super::BODY_LIMIT + 1]);
    let response = send(router.clone(), request(Method::POST, oversized)).await;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(trace.starts.load(Ordering::SeqCst), 0);

    let full = Bytes::from(vec![0; super::BODY_LIMIT]);
    let upload = Body::from_stream(futures::stream::iter([
        Ok::<_, std::io::Error>(full.clone()),
        Ok(Bytes::from_static(b"X")),
    ]));
    let response = send(router, request(Method::POST, upload)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body().into_data_stream();
    assert_eq!(body.next().await.unwrap().unwrap(), full);
    assert!(body.next().await.unwrap().is_err());
    drop(body);
    timeout(WAIT, trace.closed.notified()).await.unwrap();
    assert_eq!(trace.starts.load(Ordering::SeqCst), 1);
    assert_eq!(trace.cancelled.load(Ordering::SeqCst), 1);
    assert_eq!(trace.finalized.load(Ordering::SeqCst), 1);
}
