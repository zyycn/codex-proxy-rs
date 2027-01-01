//! WebSocket 应答和控制帧处理，分离网关的响应元数据与 Responses 业务事件

use std::time::Instant;

use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, tungstenite::Message};

use super::{Check, Scenario, Target, Verify};
use crate::metrics::Timing;

pub(crate) type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

impl Scenario {
    pub(crate) fn uses_websocket(self) -> bool {
        matches!(self, Self::Ws | Self::PluginWs)
    }

    pub(crate) fn websocket_url(self, target: &Target) -> String {
        let root = target.gateway.replacen("http:", "ws:", 1);
        if self == Self::PluginWs {
            format!("{root}{}/ws", target.plugin_path())
        } else {
            format!("{root}/v1/responses")
        }
    }

    pub(crate) async fn send_websocket(
        self,
        target: &Target,
        socket: &mut Socket,
        serial: u64,
        disconnect: bool,
        start: Instant,
    ) -> Check<Timing> {
        let id = format!("{}_{serial}", target.plan.run);
        if self == Self::PluginWs {
            return echo_ws(socket, id, serial, start).await;
        }
        let config = &target.plan.config;
        let body = json!({"model":config.model,"input":id,"stream":true,"type":"response.create"});
        let mut verify = Verify::new(config, &config.model, &id, start, disconnect);
        socket
            .send(Message::text(body.to_string()))
            .await
            .map_err(|_| "ws_send")?;
        while !verify.complete {
            let Message::Text(text) = receive(socket).await? else {
                return Err("ws_non_text".into());
            };
            verify.websocket_frame(text.as_bytes())?;
        }
        verify.finish()
    }
}

impl Verify<'_> {
    fn websocket_frame(&mut self, data: &[u8]) -> Check<()> {
        let event: Value = serde_json::from_slice(data).map_err(|_| "invalid_json")?;
        // 网关在 WS 业务帧之前单独传递响应头，不占用上游的事件序号
        if event["type"] == "response.metadata" {
            if self.sequence != 0
                || self.metadata
                || event["headers"]["x-request-id"]
                    .as_str()
                    .is_none_or(str::is_empty)
            {
                return Err("invalid_metadata".into());
            }
            self.metadata = true;
            return Ok(());
        }

        self.frame(&event)
    }
}

async fn receive(socket: &mut Socket) -> Check<Message> {
    while let Some(message) = socket.next().await {
        match message.map_err(|err| match err {
            tokio_tungstenite::tungstenite::Error::Io(_) => "ws_read_io",
            tokio_tungstenite::tungstenite::Error::Protocol(_) => "ws_read_protocol",
            _ => "ws_read",
        })? {
            Message::Ping(_) => socket.flush().await.map_err(|_| "ws_pong")?,
            Message::Pong(_) => continue,
            Message::Close(_) => break,
            frame => return Ok(frame),
        }
    }
    Err("early_ws_close".into())
}

async fn echo_ws(socket: &mut Socket, id: String, serial: u64, start: Instant) -> Check<Timing> {
    let message = if serial.is_multiple_of(2) {
        Message::binary(id.into_bytes())
    } else {
        Message::text(id)
    };
    socket.send(message.clone()).await.map_err(|_| "ws_send")?;
    if receive(socket).await? != message {
        return Err("invalid_echo".into());
    }

    Ok(Timing {
        frame: Some(start.elapsed()),
        token: None,
    })
}
