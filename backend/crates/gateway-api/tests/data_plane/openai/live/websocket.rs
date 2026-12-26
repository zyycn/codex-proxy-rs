//! 通过真实 WebSocket 验证 sideband 阻塞写入、关闭与生命周期释放

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use futures::{SinkExt, StreamExt, future::BoxFuture};
use gateway_core::lifecycle::{
    CancellationToken, ConnectionDraining, ConnectionGuard, ConnectionLifecycle,
};
use gateway_core::live::{
    LiveCallOutcome, LiveClose, LiveFrame, LiveGateway, LiveGatewayError, LiveHangupRequest,
    LiveRelay, LiveRelayGuard, LiveRelaySink, LiveRelayStream, LiveSidebandRequest,
};
use tokio::sync::Notify;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};

use super::{LIVE_KEY, LiveCapture};

#[derive(Default)]
struct Trace {
    cancellation: CancellationToken,
    draining: CancellationToken,
    claim_lost: CancellationToken,
    connections: AtomicUsize,
    claims: AtomicUsize,
    entered: Notify,
    released: Notify,
    idle: bool,
    block_close: bool,
    upstream_close: bool,
    allow_release: Notify,
}

struct Guard(Arc<Trace>);
impl ConnectionGuard for Guard {}
impl Drop for Guard {
    fn drop(&mut self) {
        self.0.connections.fetch_sub(1, Ordering::SeqCst);
        self.0.released.notify_one();
    }
}
struct Claim(Arc<Trace>);
impl LiveRelayGuard for Claim {
    fn cancellation(&self) -> gateway_core::lifecycle::CancellationToken {
        self.0.claim_lost.clone()
    }

    fn release(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            if self.0.upstream_close {
                self.0.entered.notify_one();
                self.0.allow_release.notified().await;
            }
        })
    }
}
impl Drop for Claim {
    fn drop(&mut self) {
        self.0.claims.fetch_sub(1, Ordering::SeqCst);
    }
}

struct Lifecycle(Arc<Trace>);
impl ConnectionLifecycle for Lifecycle {
    fn try_register(&self) -> Result<Box<dyn ConnectionGuard>, ConnectionDraining> {
        self.0.connections.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(Guard(self.0.clone())))
    }
    fn cancellation(&self) -> CancellationToken {
        self.0.cancellation.clone()
    }
    fn draining(&self) -> CancellationToken {
        self.0.draining.clone()
    }
    fn is_draining(&self) -> bool {
        self.0.draining.is_cancelled() || self.0.cancellation.is_cancelled()
    }
}

struct Stream(bool);
impl LiveRelayStream for Stream {
    fn next_frame(&mut self) -> BoxFuture<'_, Option<LiveFrame>> {
        if self.0 {
            return Box::pin(async {
                Some(LiveFrame::Close(Some(LiveClose {
                    code: 1001,
                    reason: "reconnect".into(),
                })))
            });
        }
        Box::pin(std::future::pending())
    }
}
struct PendingSink(Arc<Trace>);
impl LiveRelaySink for PendingSink {
    fn send_frame(&mut self, _: LiveFrame) -> BoxFuture<'_, Result<(), LiveGatewayError>> {
        Box::pin(async move {
            self.0.entered.notify_one();
            std::future::pending().await
        })
    }
    fn close(&mut self, _: Option<LiveClose>) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            if self.0.block_close {
                self.0.entered.notify_one();
                std::future::pending().await
            }
        })
    }
}
struct Gateway(Arc<Trace>);
impl LiveGateway for Gateway {
    fn open_sideband<'a>(
        &'a self,
        request: LiveSidebandRequest<'a>,
    ) -> BoxFuture<'a, Result<LiveRelay, LiveGatewayError>> {
        Box::pin(async move {
            assert!(
                request
                    .protocol_headers
                    .iter()
                    .any(|header| header.name() == "voice-session-id"
                        && header.value().as_ref() == b"voice-test")
            );
            assert_eq!(
                request
                    .protocol_headers
                    .iter()
                    .filter(|header| header.name() == "x-test-business")
                    .map(|header| header.value())
                    .collect::<Vec<_>>(),
                [b"first".as_slice(), b"second".as_slice()]
            );
            assert!(
                request
                    .protocol_headers
                    .iter()
                    .any(|h| h.name() == "originator" && h.value().as_ref() == b"foreign-client")
            );
            assert!(request.protocol_headers.iter().all(|header| {
                !["authorization", "connection", "sec-websocket-key"].contains(&header.name())
            }));
            assert!(
                request.account_scope.allows(
                    &gateway_core::account::ProviderAccountId::new("acct_api_test").unwrap()
                )
            );
            self.0.claims.fetch_add(1, Ordering::SeqCst);
            let mut relay = LiveRelay::new(
                None,
                Box::new(Stream(self.0.upstream_close)),
                Box::new(PendingSink(self.0.clone())),
            );
            relay.with_guard(Box::new(Claim(self.0.clone())));
            Ok(relay)
        })
    }
    fn hangup<'a>(
        &'a self,
        _: LiveHangupRequest<'a>,
    ) -> BoxFuture<'a, Result<LiveCallOutcome, LiveGatewayError>> {
        unreachable!("no hangup in relay lifecycle test")
    }
}

async fn blocked_relay(
    trace: &Arc<Trace>,
) -> (
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    tokio::task::JoinHandle<()>,
) {
    let admin = crate::admin::AdminTestFixture::new().await;
    let execution = Arc::new(LiveCapture {
        gateway: Some(Arc::new(Gateway(trace.clone()))),
        ..LiveCapture::default()
    });
    let router = gateway_api::initialize(
        uuid::Uuid::nil(),
        gateway_api::ApiConfig {
            asset_directory: std::env::temp_dir(),
            cors_allowed_origins: Vec::new(),
            request_timeout_seconds: None,
            request_id_header: "x-request-id".to_owned(),
        },
        execution,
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
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    let mut request = format!("ws://{address}/v1/live/call_regression")
        .into_client_request()
        .unwrap();
    request.headers_mut().insert(
        "authorization",
        format!("Bearer {LIVE_KEY}").parse().unwrap(),
    );
    for (name, value) in [
        ("voice-session-id", "voice-test"),
        ("x-test-business", "first"),
        ("x-test-business", "second"),
        ("originator", "foreign-client"),
    ] {
        request.headers_mut().append(name, value.parse().unwrap());
    }
    let (mut socket, _) = connect_async(request).await.unwrap();
    if trace.upstream_close || trace.idle {
        return (socket, server);
    }
    if trace.block_close {
        socket.send(Message::Close(None)).await.unwrap();
    } else {
        socket.send(Message::Text("test".into())).await.unwrap();
    }
    tokio::time::timeout(Duration::from_secs(2), trace.entered.notified())
        .await
        .expect("relay entered blocked sink");
    (socket, server)
}

async fn assert_released(trace: &Trace) {
    tokio::time::timeout(Duration::from_secs(2), trace.released.notified())
        .await
        .expect("connection released promptly");
    assert_eq!(trace.connections.load(Ordering::SeqCst), 0);
    assert_eq!(trace.claims.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn upstream_close_waits_for_claim_release_before_notifying_client() {
    let trace = Arc::new(Trace {
        upstream_close: true,
        ..Trace::default()
    });
    let (mut socket, server) = blocked_relay(&trace).await;
    tokio::time::timeout(Duration::from_secs(2), async {
        tokio::select! {
            frame = socket.next() => panic!("client notified before release: {frame:?}"),
            () = trace.entered.notified() => {}
        }
        assert_eq!(trace.claims.load(Ordering::SeqCst), 1);
        trace.allow_release.notify_one();
        let Some(Ok(Message::Close(Some(close)))) = socket.next().await else {
            panic!("missing upstream close frame");
        };
        assert_eq!(trace.claims.load(Ordering::SeqCst), 0);
        assert_eq!(u16::from(close.code), 1001);
        assert_eq!(close.reason.as_str(), "reconnect");
    })
    .await
    .expect("relay shutdown");
    assert_released(&trace).await;
    server.abort();
}

#[tokio::test]
async fn live_drain_closes_idle_sideband_for_reconnect_without_forced_cancellation() {
    let trace = Arc::new(Trace {
        idle: true,
        ..Trace::default()
    });
    let (mut socket, server) = blocked_relay(&trace).await;
    trace.draining.cancel();
    let frame = tokio::time::timeout(Duration::from_secs(2), socket.next())
        .await
        .unwrap();
    let Some(Ok(Message::Close(Some(close)))) = frame else {
        panic!("missing drain close frame");
    };
    assert_eq!(u16::from(close.code), 1001);
    assert!(!trace.cancellation.is_cancelled());
    assert_released(&trace).await;
    server.abort();
}

#[tokio::test]
async fn live_shutdown_cancels_blocked_send_and_releases_both_guards() {
    let trace = Arc::new(Trace::default());
    let (_socket, server) = blocked_relay(&trace).await;
    trace.cancellation.cancel();
    assert_released(&trace).await;
    server.abort();
}

#[tokio::test]
async fn live_shutdown_cancels_blocked_close_and_releases_both_guards() {
    let trace = Arc::new(Trace {
        block_close: true,
        ..Trace::default()
    });
    let (_socket, server) = blocked_relay(&trace).await;
    trace.cancellation.cancel();
    assert_released(&trace).await;
    server.abort();
}

#[tokio::test]
async fn live_close_deadline_releases_both_guards_without_shutdown() {
    let trace = Arc::new(Trace {
        block_close: true,
        ..Trace::default()
    });
    let (_socket, server) = blocked_relay(&trace).await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(6)).await;
    assert_released(&trace).await;
    server.abort();
}

#[tokio::test]
async fn live_lease_loss_cancels_blocked_send_and_releases_guards() {
    let trace = Arc::new(Trace::default());
    let (_socket, server) = blocked_relay(&trace).await;
    trace.claim_lost.cancel();
    assert_released(&trace).await;
    server.abort();
}
