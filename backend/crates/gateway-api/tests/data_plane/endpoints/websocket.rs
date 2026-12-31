//! 通过真实回环握手检查端点消息、背压下的取消和执行会话终结。

use bytes::Bytes;
use futures::{SinkExt as _, StreamExt as _, future::BoxFuture, stream::BoxStream};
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
    lifecycle::{CancellationToken, ConnectionDraining, ConnectionGuard, ConnectionLifecycle},
    operation::{HttpUploadError, Operation},
    routing::{EndpointAccount, ProviderEndpoint, PublicModelId},
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime},
};
use tokio::{sync::Notify, time::timeout};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Message, client::IntoClientRequest, protocol::frame::coding::CloseCode},
};

const PATH: &str = "/v1/echo/socket";
const KEY: &str = "endpoint-ws-key";
const WAIT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy)]
enum Script {
    Echo,
    HeadOnly,
    Block,
    Invalid(&'static [u8]),
}

#[derive(Default)]
struct Trace {
    starts: AtomicUsize,
    commits: AtomicUsize,
    cancellations: AtomicUsize,
    finalizations: AtomicUsize,
    waiting: Notify,
    released: Notify,
    draining: CancellationToken,
    cancellation: CancellationToken,
}

struct Guard(Arc<Trace>);
impl ConnectionGuard for Guard {}
impl Drop for Guard {
    fn drop(&mut self) {
        self.0.released.notify_one();
    }
}

struct Lifecycle(Arc<Trace>);
impl ConnectionLifecycle for Lifecycle {
    fn try_register(&self) -> Result<Box<dyn ConnectionGuard>, ConnectionDraining> {
        if self.is_draining() {
            return Err(ConnectionDraining);
        }
        Ok(Box::new(Guard(Arc::clone(&self.0))))
    }
    fn draining(&self) -> CancellationToken {
        self.0.draining.clone()
    }
    fn cancellation(&self) -> CancellationToken {
        self.0.cancellation.clone()
    }
    fn is_draining(&self) -> bool {
        self.0.draining.is_cancelled()
    }
}

struct Execution {
    trace: Arc<Trace>,
    client: AuthenticatedClient,
    script: Script,
}

impl ExecutionService for Execution {
    fn has_endpoint(&self, method: &str, path: &str, websocket: bool) -> bool {
        method == "GET" && path == PATH && websocket
    }
    fn authenticate(
        &self,
        plaintext: &str,
    ) -> Result<AuthenticatedClient, ClientAuthenticationError> {
        (plaintext == KEY)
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
        panic!("dynamic endpoint reached model execution")
    }
    fn start_provider_endpoint(
        &self,
        request: StartProviderExecution,
    ) -> BoxFuture<'_, Result<StartedExecution, GatewayError>> {
        Box::pin(async move {
            self.trace.starts.fetch_add(1, Ordering::SeqCst);
            assert_eq!(request.metadata.transport, ClientTransport::WebSocket);
            assert!(request.metadata.stream);
            let Operation::ProviderHttp(request) = request.operation else {
                panic!("expected endpoint")
            };
            let matched = request.matched_endpoint().unwrap();
            assert_eq!(matched.endpoint.operation, "echo.socket");
            if let Some(model) = &matched.requested_model {
                assert_eq!(
                    matched.upstream_model.as_ref().unwrap().as_str(),
                    "echo-upstream"
                );
                match model.as_str() {
                    "p-echo/render" => assert_eq!(
                        request.query(),
                        Some("format=raw&model=p-echo%2Frender&x=%2F")
                    ),
                    "render-alias" => assert_eq!(request.query(), Some("model=render-alias")),
                    _ => panic!("unexpected model selection"),
                }
            } else {
                assert_eq!(request.query(), Some("format=raw"));
            }
            assert!(request.headers().iter().all(|header| {
                !header.name().starts_with("sec-websocket-")
                    && !matches!(header.name(), "connection" | "upgrade" | "authorization")
            }));
            assert!(request.payload().body().is_empty());
            let input = request.payload().upload().unwrap().take().unwrap();
            Ok(StartedExecution {
                request_id: ModelRequestId::new("req_ws_endpoint").unwrap(),
                created_at: SystemTime::now(),
                stream: true,
                session: Box::new(Session {
                    trace: self.trace.clone(),
                    script: self.script,
                    input,
                    step: 0,
                    finalized: false,
                }),
            })
        })
    }
}

struct Session {
    trace: Arc<Trace>,
    script: Script,
    input: BoxStream<'static, Result<Bytes, HttpUploadError>>,
    step: usize,
    finalized: bool,
}

fn wire(data: Bytes) -> ProviderEvent {
    ProviderEvent::wire(ProtocolWireEvent::raw_http_body("provider-http", data).unwrap())
}

impl ExecutionSession for Session {
    fn next_event(&mut self) -> BoxFuture<'_, Result<Option<CoordinatedEvent>, EngineError>> {
        Box::pin(async move {
            let event = match (self.script, self.step) {
                (Script::Block, _) => {
                    self.trace.waiting.notify_one();
                    return std::future::pending().await;
                }
                (Script::Invalid(data), _) => {
                    // 即使首帧合法，同批次出现非法输出时也不能写出前缀。
                    return CoordinatedEvent::try_batch(
                        vec![
                            wire(Bytes::from_static(&[2, 42])),
                            wire(Bytes::from_static(data)),
                        ],
                        CommitRequirement::CommitBeforeDelivery,
                    )
                    .map(Some);
                }
                (Script::Echo, 0..=3) => {
                    let data = self.input.next().await.unwrap().unwrap();
                    assert_eq!(data[0], if self.step.is_multiple_of(2) { 1 } else { 2 });
                    let frame = wire(data);
                    if self.step == 0 {
                        frame.with_fact(GatewayEvent::Started(ResponseMeta::for_provider_endpoint(
                            "ws",
                        )))
                    } else {
                        frame
                    }
                }
                (Script::HeadOnly, 0) => ProviderEvent::canonical(GatewayEvent::Started(
                    ResponseMeta::for_provider_endpoint("ws"),
                ))
                .with_endpoint_head(101, vec![]),
                (Script::HeadOnly, 1) | (Script::Echo, 4) => ProviderEvent::canonical(
                    GatewayEvent::Completed(ResponseMeta::for_provider_endpoint("ws")),
                ),
                _ => {
                    self.finalized = true;
                    self.trace.finalizations.fetch_add(1, Ordering::SeqCst);
                    return Ok(None);
                }
            };
            let requirement = if self.step == 0 {
                CommitRequirement::CommitBeforeDelivery
            } else {
                CommitRequirement::AlreadyCommitted
            };
            self.step += 1;
            Ok(Some(CoordinatedEvent::single(event, requirement)))
        })
    }
    fn collect_uncommitted(&mut self) -> BoxFuture<'_, Result<Vec<ProviderEvent>, EngineError>> {
        panic!("WebSocket must remain streaming")
    }
    fn response_headers(&self) -> &[ProviderResponseHeader] {
        &[]
    }
    fn commit_downstream(&mut self, status: Option<u16>) -> BoxFuture<'_, Result<(), EngineError>> {
        assert_eq!(status, Some(101));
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
        self.trace.cancellations.fetch_add(1, Ordering::SeqCst);
    }
    fn detach_finalize(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            self.trace.finalizations.fetch_add(1, Ordering::SeqCst);
        })
    }
}

struct Server {
    address: std::net::SocketAddr,
    task: tokio::task::JoinHandle<()>,
    trace: Arc<Trace>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Server {
    async fn new(script: Script) -> Self {
        Self::with_model(script, None).await
    }

    async fn with_model(script: Script, model: Option<&str>) -> Self {
        let trace = Arc::new(Trace::default());
        let execution = Execution {
            trace: Arc::clone(&trace),
            script,
            client: super::endpoint_client(
                KEY,
                ProviderEndpoint {
                    method: "GET".into(),
                    path: PATH.into(),
                    operation: "echo.socket".into(),
                    model: model.map(str::to_owned),
                    account: EndpointAccount::None,
                    websocket: true,
                },
            ),
        };
        let admin = crate::admin::AdminTestFixture::new().await;
        let router = gateway_api::initialize(
            uuid::Uuid::nil(),
            gateway_api::ApiConfig {
                asset_directory: std::env::temp_dir(),
                cors_allowed_origins: Vec::new(),
                request_timeout_seconds: None,
                request_id_header: "x-request-id".to_owned(),
            },
            Arc::new(execution),
            admin.services,
            Vec::new(),
            Arc::new(crate::data_plane::EmptyWorkerHealth),
            Arc::new(Lifecycle(trace.clone())),
            Arc::new(crate::support::RecordingDiagnostics::default()),
        )
        .unwrap()
        .router();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self {
            address,
            task,
            trace,
        }
    }

    fn request(&self, key: &str) -> http::Request<()> {
        self.request_with_query(key, "format=raw")
    }

    fn request_with_query(&self, key: &str, query: &str) -> http::Request<()> {
        let mut request = format!("ws://{}{PATH}?{query}", self.address)
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert("authorization", format!("Bearer {key}").parse().unwrap());
        request
    }

    async fn check(&self, cancelled: bool) {
        timeout(WAIT, self.trace.released.notified())
            .await
            .expect("connection released");
        assert_eq!(self.trace.starts.load(Ordering::SeqCst), 1);
        assert_eq!(self.trace.finalizations.load(Ordering::SeqCst), 1);
        assert_eq!(
            self.trace.cancellations.load(Ordering::SeqCst),
            usize::from(cancelled)
        );
        assert_eq!(
            self.trace.commits.load(Ordering::SeqCst),
            usize::from(!cancelled)
        );
    }
}

#[tokio::test]
async fn model_handshake_selects_by_qualified_name_or_alias_without_rewriting_query() {
    for accepted in [
        "format=raw&model=p-echo%2Frender&x=%2F",
        "model=render-alias",
    ] {
        let server = Server::with_model(Script::HeadOnly, Some("$model")).await;
        for (query, expected) in [
            ("format=raw", 400),
            ("model=%20", 400),
            ("model=render-alias&%6Dodel=p-echo%2Frender", 400),
            ("model=p-other%2Frender", 404),
        ] {
            let error = connect_async(server.request_with_query(KEY, query))
                .await
                .unwrap_err();
            let tokio_tungstenite::tungstenite::Error::Http(response) = error else {
                panic!("expected handshake rejection");
            };
            assert_eq!(response.status().as_u16(), expected);
            if expected == 400 {
                let body: serde_json::Value =
                    serde_json::from_slice(response.body().as_deref().unwrap()).unwrap();
                assert_eq!(body["error"]["code"], "invalid_model");
            }
        }
        assert_eq!(server.trace.starts.load(Ordering::SeqCst), 0);
        let (mut client, _) = connect_async(server.request_with_query(KEY, accepted))
            .await
            .unwrap();
        let last = timeout(WAIT, client.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(last, Message::Close(Some(frame)) if frame.code == CloseCode::Normal));
        server.check(false).await;
    }
}

#[tokio::test]
async fn authenticated_endpoint_echoes_text_binary_and_empty_messages_before_settlement() {
    let server = Server::new(Script::Echo).await;
    let error = connect_async(server.request("invalid")).await.unwrap_err();
    assert!(
        matches!(error, tokio_tungstenite::tungstenite::Error::Http(response) if response.status() == 401)
    );
    assert_eq!(server.trace.starts.load(Ordering::SeqCst), 0);
    let (mut client, _) = connect_async(server.request(KEY)).await.unwrap();
    let ping = Bytes::from_static(b"local");
    client.send(Message::Ping(ping.clone())).await.unwrap();
    assert_eq!(
        timeout(WAIT, client.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        Message::Pong(ping)
    );
    let messages = [
        Message::Text("雪\0".into()),
        Message::Binary(Bytes::from_static(&[0, 255, 1])),
        Message::Text("".into()),
        Message::Binary(Bytes::new()),
    ];
    for message in &messages {
        client.send(message.clone()).await.unwrap();
    }
    for expected in messages {
        assert_eq!(
            timeout(WAIT, client.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            expected
        );
    }
    let last = timeout(WAIT, client.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(last, Message::Close(Some(frame)) if frame.code == CloseCode::Normal));
    server.check(false).await;
}

#[tokio::test]
async fn explicit_handshake_and_completion_facts_never_produce_data_messages() {
    let server = Server::new(Script::HeadOnly).await;
    let (mut client, _) = connect_async(server.request(KEY)).await.unwrap();
    let response = timeout(WAIT, client.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(response, Message::Close(Some(frame)) if frame.code == CloseCode::Normal));
    server.check(false).await;
}

#[tokio::test]
async fn disconnect_drain_and_shutdown_finalize_a_waiting_execution_once() {
    for stop in ["close", "drain", "shutdown"] {
        let server = Server::new(Script::Block).await;
        let (mut client, _) = connect_async(server.request(KEY)).await.unwrap();
        timeout(WAIT, server.trace.waiting.notified())
            .await
            .unwrap();
        if stop == "close" {
            client.close(None).await.unwrap();
        } else {
            // 插件没有读取上传内容，排空和强制终止仍须中断背压。
            for _ in 0..3 {
                client
                    .send(Message::Binary(Bytes::from_static(b"blocked")))
                    .await
                    .unwrap();
            }
            if stop == "drain" {
                server.trace.draining.cancel();
            } else {
                server.trace.cancellation.cancel();
            }
        }
        server.check(true).await;
    }
}

#[tokio::test]
async fn invalid_provider_messages_never_commit_or_replay() {
    for invalid in [&[0, 1][..], &[1, 255], &[]] {
        let server = Server::new(Script::Invalid(invalid)).await;
        let (mut client, _) = connect_async(server.request(KEY)).await.unwrap();
        let response = timeout(WAIT, client.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(response, Message::Close(Some(frame)) if frame.code == CloseCode::Error));
        server.check(true).await;
    }
}
