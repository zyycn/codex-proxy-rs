//! 入口的单次远端传输，只有原连接持有者的明确回执可以确认未发送

use std::io;

use bytes::Bytes;
use futures::SinkExt;
use gateway_core::{lifecycle::CancellationToken, upstream::SocketLink};
use tokio::sync::mpsc;
use tungstenite::{Message, protocol::CloseFrame};
use uuid::Uuid;

use super::super::{
    CodexWebSocketExchangeError,
    control::{PumpCommand, UploadOutcome},
    model::ResponseCreateOpening,
    pool::{CodexWebSocketPool, CodexWebSocketPoolKey, PooledWebSocketConnection},
    pump::PumpedWebSocket,
};
use super::{
    CLOSED, CONTROL, CONTROL_SENT, EVENT, Opening, PREPARE_TIMEOUT, REJECTED, RETAIN, RETAINED,
    SENT, Scope, read, send,
};
use crate::transport::protocol::responses::SocketLocation;

pub(in crate::transport::websocket) async fn open(
    pool: &CodexWebSocketPool,
    key: &CodexWebSocketPoolKey,
    request: &ResponseCreateOpening,
    previous: &SocketLocation,
    response_id: &str,
    downstream: Option<&CancellationToken>,
) -> io::Result<PooledWebSocketConnection> {
    let relay = pool.relay.as_ref().ok_or(io::ErrorKind::NotConnected)?;
    let attempt = request
        .socket_attempt
        .as_ref()
        .ok_or(io::ErrorKind::InvalidInput)?;
    let scope = Scope {
        response_id: response_id.to_owned(),
        logical_key: key.logical_digest().ok_or(io::ErrorKind::InvalidInput)?,
        search: request.codex_search_declared,
        bound: downstream.is_some() && !key.downstream_connection_id.is_empty(),
        deadline: attempt.deadline,
    };
    let id = Uuid::parse_str(&previous.connection).map_err(io::Error::other)?;
    let attempt_id = format!(
        "{}:{}:{}",
        relay.instance_id(),
        attempt.request,
        attempt.attempt
    );
    let mut link = relay
        .open(
            &previous.instance,
            &attempt_id,
            &previous.connection,
            &previous.generation,
            serde_json::to_vec(&scope)?.into(),
        )
        .await?;
    let raw = tokio::time::timeout(PREPARE_TIMEOUT, read(&mut link))
        .await
        .map_err(|_| io::ErrorKind::TimedOut)??;
    let opening: Opening = serde_json::from_slice(&raw)?;
    if opening.next.instance != previous.instance
        || opening.next.connection != previous.connection
        || opening.next.generation == previous.generation
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let token = if let Some(cancel) = downstream.filter(|_| scope.bound) {
        pool.register_downstream(key, cancel);
        pool.release_downstream_connections(&key.downstream_connection_id)
            .await;
        pool.bind_remote(&key.downstream_connection_id)
    } else {
        pool.shutdown.child_token()
    };
    let mut websocket = PumpedWebSocket::delegated(id, link, token);
    websocket.next_location = Some(opening.next.clone());
    Ok(PooledWebSocketConnection {
        websocket,
        metadata: opening.into_metadata(),
        created_at: tokio::time::Instant::now(),
        lifetime: pool.config.into(),
        continuation: super::super::continuation::WebSocketContinuationState::delegated(
            scope.response_id,
        ),
        initial_search_declared: None,
    })
}

pub(in crate::transport::websocket) async fn pump(
    mut link: SocketLink,
    mut commands: mpsc::Receiver<PumpCommand>,
    messages: mpsc::Sender<Result<Message, CodexWebSocketExchangeError>>,
) {
    let Some(PumpCommand::Upload {
        text,
        admission_deadline,
        accepted,
    }) = commands.recv().await
    else {
        return;
    };
    if tokio::time::Instant::now() >= admission_deadline {
        return;
    }
    let (ack, rx) = tokio::sync::oneshot::channel();
    if accepted.send(rx).is_err() {
        return;
    }
    // 核销只允许准备，第一帧才授权发送；从这里起断开必须视作结果未知
    if link.send.send(Bytes::from(text)).await.is_err() {
        return;
    }
    match read(&mut link).await.as_deref() {
        Ok(SENT) => {
            if ack.send(Ok(UploadOutcome::Flushed)).is_err() {
                return;
            }
        }
        Ok(REJECTED) => {
            let _ = ack.send(Err(CodexWebSocketExchangeError::SendNotStarted));
            return;
        }
        _ => return,
    }
    let mut pending = None;
    loop {
        tokio::select! {
            command = commands.recv(), if pending.is_none() => {
                let Some(PumpCommand::Send { message, ack }) = command else { return };
                if ack.is_closed() {
                    continue;
                }
                let result = match message {
                    Message::Text(text) => send(&mut link, CONTROL, text.as_bytes()).await,
                    Message::Binary(bytes) if bytes.as_ref() == RETAIN => link.send.send(bytes).await,
                    _ => return,
                };
                if result.is_err() {
                    return;
                }
                pending = Some(ack);
            }
            frame = read(&mut link) => {
                let Ok(frame) = frame else { return };
                let message = match frame.as_ref() {
                    CONTROL_SENT | RETAINED => {
                        let Some(ack) = pending.take() else { return };
                        let _ = ack.send(Ok(()));
                        continue;
                    }
                    [EVENT, ..] => {
                        let Ok(text) = tungstenite::Utf8Bytes::try_from(frame.slice(1..)) else { return };
                        Message::Text(text)
                    }
                    [CLOSED, high, low, reason @ ..] => Message::Close(Some(CloseFrame {
                        code: u16::from_be_bytes([*high, *low]).into(),
                        reason: String::from_utf8_lossy(reason).into_owned().into(),
                    })),
                    _ => return,
                };
                if messages.send(Ok(message)).await.is_err() {
                    return;
                }
            }
        }
    }
}
