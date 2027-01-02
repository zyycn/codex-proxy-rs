//! 持有每个并发客户端的 HTTP 会话标识和可复用的 WebSocket 连接

use std::time::{Duration, Instant};

use reqwest::header::{AUTHORIZATION, HeaderValue};
use tokio_tungstenite::{connect_async, tungstenite::client::IntoClientRequest};
use uuid::Uuid;

use crate::{
    metrics::Timing,
    scenarios::{Scenario, Socket, Target},
};

pub(super) struct Worker {
    http_session: HeaderValue,
    socket: Option<Socket>,
    opened: Instant,
    last_frame: Instant,
    pub connections: u64,
}

impl Worker {
    pub(super) fn new() -> Result<Self, reqwest::header::InvalidHeaderValue> {
        // 一个串行客户端模拟一个 HTTP 会话，避免每轮新建上游连接干扰稳态测量
        Ok(Self {
            http_session: HeaderValue::from_str(&Uuid::new_v4().to_string())?,
            socket: None,
            opened: Instant::now(),
            last_frame: Instant::now(),
            connections: 0,
        })
    }

    pub(super) async fn execute(
        &mut self,
        target: &Target,
        kind: Scenario,
        serial: u64,
        disconnect: bool,
        start: Instant,
    ) -> Result<Timing, String> {
        if !kind.uses_websocket() {
            return kind
                .send_http(target, &self.http_session, serial, disconnect, start)
                .await;
        }
        // 超时或断流时丢弃本轮连接，避免下一轮读到残帧
        let mut socket = self.open(target, kind).await?;
        let timing = kind
            .send_websocket(target, &mut socket, serial, disconnect, start)
            .await?;
        self.last_frame = Instant::now();
        self.socket = Some(socket);
        Ok(timing)
    }

    async fn open(&mut self, target: &Target, kind: Scenario) -> Result<Socket, String> {
        // 混合负载下同一客户端可能长时间只做 HTTP，期间没有轮询 WS 心跳
        // 发包前主动轮换空闲连接和接近一小时上限的连接，已发送的请求绝不补发
        if let Some(socket) = self.socket.take()
            && self.last_frame.elapsed() < Duration::from_secs(20)
            && self.opened.elapsed() < Duration::from_secs(59 * 60)
        {
            return Ok(socket);
        }

        let url = kind.websocket_url(target);
        let mut request = url.into_client_request().map_err(|_| "bad_ws_url")?;
        request
            .headers_mut()
            .insert(AUTHORIZATION, target.auth.clone());
        request.headers_mut().insert(
            "session-id",
            HeaderValue::from_str(&Uuid::new_v4().to_string()).map_err(|_| "bad_session")?,
        );
        let (socket, _) = connect_async(request).await.map_err(|_| "ws_connect")?;
        self.opened = Instant::now();
        self.connections += 1;
        Ok(socket)
    }
}
