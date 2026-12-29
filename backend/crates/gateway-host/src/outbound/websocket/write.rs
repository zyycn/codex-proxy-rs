//! 独占写入一条消息，按帧约束缓冲区与取消时的发送状态

use std::time::Duration;

use futures::SinkExt as _;
use tokio::{sync::watch, time::Instant};
use tokio_tungstenite::tungstenite::{
    Message,
    protocol::frame::{
        Frame,
        coding::{Data, OpCode},
    },
};

use super::{HttpError, HttpErrorKind, ManagedWebSocket, WebSocketMessage, timeout_error};

// 发送库按整帧准备写缓冲，限制慢写时的搬移量和复用连接保留的容量
const FRAGMENT_BYTES: usize = 512 * 1024;

impl ManagedWebSocket {
    pub async fn send(
        &self,
        message: WebSocketMessage,
        timeout: Duration,
    ) -> Result<(), HttpError> {
        let deadline = Instant::now() + timeout;
        let mut writer = tokio::select! {
            biased;
            () = self.closed() => return Err(closed_before_send()),
            lock = tokio::time::timeout_at(deadline, self.writer.lock()) => {
                lock.map_err(|_| HttpError::invalid("WebSocket deadline").with_kind(HttpErrorKind::Timeout))?
            }
        };
        let sink = writer.as_mut().ok_or_else(closed_before_send)?;
        let (mut data, mut opcode) = match message {
            WebSocketMessage::Text(text) => (text.into(), Data::Text),
            WebSocketMessage::Binary(bytes) => (bytes, Data::Binary),
        };
        let mut guard = PendingSend(None);
        // 整条消息共用写锁和期限，帧之间只能插入协议控制帧
        let write = async {
            if self.is_closed() {
                return Err(closed_before_send());
            }
            guard.0 = Some(&self.closed);
            loop {
                let chunk = data.split_to(data.len().min(FRAGMENT_BYTES));
                let frame = Frame::message(chunk, OpCode::Data(opcode), data.is_empty());
                sink.send(Message::Frame(frame))
                    .await
                    .map_err(|_| HttpError::sent("WebSocket send"))?;
                if data.is_empty() {
                    return Ok(());
                }
                opcode = Data::Continue;
            }
        };
        tokio::select! {
            biased;
            () = self.closed() => {
                return Err(if guard.0.is_none() { closed_before_send() } else { HttpError::sent("WebSocket closed") });
            }
            result = tokio::time::timeout_at(deadline, write) => {
                result.map_err(|_| timeout_error())??;
            }
        }
        guard.0 = None;
        Ok(())
    }
}

// 写入被取消时可能已有部分数据进入底层缓冲，禁止后续帧继续复用
struct PendingSend<'a>(Option<&'a watch::Sender<bool>>);

impl Drop for PendingSend<'_> {
    fn drop(&mut self) {
        if let Some(signal) = self.0 {
            signal.send_replace(true);
        }
    }
}

fn closed_before_send() -> HttpError {
    HttpError::invalid("WebSocket closed").with_kind(HttpErrorKind::Transport)
}
