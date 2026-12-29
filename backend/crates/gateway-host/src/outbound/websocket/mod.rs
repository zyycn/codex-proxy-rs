//! 受管 WebSocket 的握手、消息收发、超时与连接关闭

mod pump;
mod write;

use std::{sync::Arc, time::Duration};

use bytes::Bytes;
use futures::stream::SplitSink;
use gateway_core::account::OutboundProxy;
use hyper_util::rt::TokioIo;
use tokio::sync::{Mutex, watch};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        Message,
        handshake::{client::generate_key, derive_accept_key},
        protocol::{Role, WebSocketConfig},
    },
};

use super::{HttpBody, HttpClient, HttpError, HttpErrorKind, HttpRequest, NetworkPolicy};

const MAX_MESSAGE_BYTES: usize = 64 * 1024 * 1024;
const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

type Socket = WebSocketStream<TokioIo<hyper::upgrade::Upgraded>>;
type Writer = Arc<Mutex<Option<SplitSink<Socket, Message>>>>;

/// 读写分别串行，允许等待输出时发送控制消息；关闭会唤醒在途操作并释放容量
pub struct ManagedWebSocket {
    handshake_version: http::Version,
    handshake_headers: Vec<(String, Vec<u8>)>,
    writer: Writer,
    reader: Mutex<pump::Receiver>,
    closed: watch::Sender<bool>,
}

pub enum WebSocketMessage {
    Text(String),
    Binary(Bytes),
}

pub struct WebSocketResponse {
    pub status: u16,
    pub version: http::Version,
    pub headers: Vec<(String, Vec<u8>)>,
    pub connection: Option<ManagedWebSocket>,
    pub body: Option<HttpBody>,
}

impl HttpClient {
    /// 使用与 HTTP 相同的 DNS、代理、证书和容量边界执行 HTTP/1.1 Upgrade
    pub async fn open_websocket(
        &self,
        request: HttpRequest,
        proxy: Option<&OutboundProxy>,
        network: &NetworkPolicy,
        timeout: Duration,
    ) -> Result<WebSocketResponse, HttpError> {
        if request.method != "GET"
            || !request.body.is_empty()
            || request
                .headers
                .iter()
                .any(|(name, _)| name.to_ascii_lowercase().starts_with("sec-websocket-"))
        {
            return Err(HttpError::invalid("WebSocket request"));
        }
        let key = generate_key();
        let mut response = self
            .send(request, proxy, network, timeout, None, Some(&key))
            .await?;
        if response.status != 101 {
            let response = response.into_http();
            return Ok(WebSocketResponse {
                status: response.status,
                version: response.version,
                headers: response.headers,
                connection: None,
                body: Some(response.body),
            });
        }
        let headers = response.response.headers();
        if headers
            .get("sec-websocket-accept")
            .and_then(|value| value.to_str().ok())
            != Some(derive_accept_key(key.as_bytes()).as_str())
            || !headers
                .get("upgrade")
                .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"websocket"))
            || !headers
                .get("connection")
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| {
                    value
                        .split(',')
                        .any(|part| part.trim().eq_ignore_ascii_case("upgrade"))
                })
            || headers.contains_key("sec-websocket-extensions")
            || headers.contains_key("sec-websocket-protocol")
        {
            return Err(HttpError::sent("WebSocket handshake"));
        }
        let upgraded = tokio::time::timeout_at(
            response.deadline,
            hyper::upgrade::on(&mut response.response),
        )
        .await
        .map_err(|_| timeout_error())?
        .map_err(|_| HttpError::sent("WebSocket upgrade"))?;
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE_BYTES))
            .max_frame_size(Some(MAX_FRAME_BYTES));
        let socket =
            WebSocketStream::from_raw_socket(TokioIo::new(upgraded), Role::Client, Some(config))
                .await;
        let (writer, reader, closed) = pump::start(socket, response.permit);
        Ok(WebSocketResponse {
            status: response.status,
            version: response.response.version(),
            headers: response.headers.clone(),
            connection: Some(ManagedWebSocket {
                handshake_version: response.response.version(),
                handshake_headers: response.headers,
                writer,
                reader: Mutex::new(reader),
                closed,
            }),
            body: None,
        })
    }
}

impl ManagedWebSocket {
    /// 连接复用仍可读取最初握手的原始元数据，不伪造一次新握手
    #[must_use]
    pub const fn handshake_version(&self) -> http::Version {
        self.handshake_version
    }

    #[must_use]
    pub fn handshake_headers(&self) -> &[(String, Vec<u8>)] {
        &self.handshake_headers
    }

    pub async fn read(&self, timeout: Duration) -> Result<Option<WebSocketMessage>, HttpError> {
        match tokio::time::timeout(timeout, async { self.reader.lock().await.read().await }).await {
            Ok(result) => result,
            Err(_) => {
                self.close().await;
                Err(timeout_error())
            }
        }
    }

    #[must_use]
    pub fn is_closed(&self) -> bool {
        *self.closed.borrow()
    }

    /// 允许空闲连接池订阅终止事件，不持有连接及其接收队列
    pub fn closed(&self) -> impl Future<Output = ()> + Send + 'static + use<> {
        let mut signal = self.closed.subscribe();
        async move {
            let _ = signal.wait_for(|closed| *closed).await;
        }
    }

    /// 取消在途读写，等待收包任务释放两端与容量
    pub async fn close(&self) {
        self.closed.send_replace(true);
        self.reader.lock().await.close().await;
    }
}

impl Drop for ManagedWebSocket {
    fn drop(&mut self) {
        self.closed.send_replace(true);
    }
}

fn timeout_error() -> HttpError {
    HttpError::sent("WebSocket deadline").with_kind(HttpErrorKind::Timeout)
}
