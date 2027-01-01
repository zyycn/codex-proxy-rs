//! 本机独占原连接并发送一次，终态归池后只允许仍持有绑定的控制流

use std::{io, time::SystemTime};

use async_trait::async_trait;
use bytes::Bytes;
use futures::SinkExt;
use gateway_core::{
    engine::response_control::{InFlightInterruptPolicy, ResponseControl},
    lifecycle::CancellationToken,
    upstream::{SocketLink, SocketOwner},
};
use serde_json::Value;
use tungstenite::Message;
use uuid::Uuid;

use super::super::{
    CodexWebSocketExchangeError,
    exchange::WebSocketTerminalKind,
    pool::{CodexWebSocketPool, PoolTarget, WebSocketPoolAcquire},
};
use super::{
    CLOSED, CONTROL, CONTROL_SENT, EVENT, Opening, PREPARE_TIMEOUT, REJECTED, RETAIN, RETAINED,
    SENT, Scope, read, send,
};
use crate::transport::protocol::{responses::SocketLocation, websocket::websocket_event_type};

struct Binding(CancellationToken);

impl Drop for Binding {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

#[async_trait]
impl SocketOwner for CodexWebSocketPool {
    async fn execute(&self, socket: String, generation: String, scope: Bytes, link: SocketLink) {
        let Some(relay) = &self.relay else { return };
        // 只使用 Host 已核销的连接代次，业务帧不能指定第二个目标
        let previous = SocketLocation {
            instance: relay.instance_id().to_owned(),
            connection: socket,
            generation,
        };
        let Ok(scope) = serde_json::from_slice::<Scope>(&scope) else {
            return;
        };
        let deadline = scope
            .deadline
            .map(gateway_core::lifecycle::Deadline::from)
            .unwrap_or_default();
        if deadline.is_elapsed() {
            return;
        }
        tokio::select! {
            biased;
            () = self.shutdown.cancelled() => {}
            () = deadline.wait() => {}
            _ = self.delegate(previous, scope, link) => {}
        }
    }
}

impl CodexWebSocketPool {
    async fn delegate(
        &self,
        previous: SocketLocation,
        scope: Scope,
        mut link: SocketLink,
    ) -> io::Result<()> {
        let key = self
            .local_key(&previous)
            .ok_or(io::ErrorKind::NotConnected)?;
        if key.logical_digest().as_ref() != Some(&scope.logical_key) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let binding = scope.bound.then(|| Binding(CancellationToken::new()));
        let key = key.with_downstream_connection_id(if scope.bound {
            Uuid::new_v4().to_string()
        } else {
            String::new()
        });
        let WebSocketPoolAcquire::Reused {
            mut connection,
            lease,
        } = self
            .acquire(
                &key,
                PoolTarget::Continuation {
                    response_id: &scope.response_id,
                    expected: Some(&previous),
                },
                scope.search == Some(true),
                None,
                binding.as_ref().map(|item| &item.0),
            )
            .await
        else {
            return Err(io::ErrorKind::NotConnected.into());
        };
        let next = lease
            .next_location(connection.websocket.connection_id())
            .ok_or(io::ErrorKind::NotConnected)?;
        let opening = Opening::from_metadata(next.clone(), &connection.metadata);
        link.send.send(serde_json::to_vec(&opening)?.into()).await?;
        let raw = tokio::time::timeout(PREPARE_TIMEOUT, read(&mut link))
            .await
            .map_err(|_| io::ErrorKind::TimedOut)??;
        if !valid_create(&raw, &scope, &connection) {
            return link.send.send(Bytes::from_static(REJECTED)).await;
        }
        let text = tungstenite::Utf8Bytes::try_from(raw).map_err(io::Error::other)?;
        let uploaded = tokio::select! {
            biased;
            _ = read(&mut link) => return Err(io::ErrorKind::ConnectionAborted.into()),
            sent = connection.websocket.upload(text) => sent,
        };
        match uploaded {
            Ok(_) => link.send.send(Bytes::from_static(SENT)).await?,
            Err(CodexWebSocketExchangeError::SendNotStarted) => {
                return link.send.send(Bytes::from_static(REJECTED)).await;
            }
            Err(_) => return Err(io::ErrorKind::ConnectionAborted.into()),
        }
        connection.continuation.begin_websocket_request(false);
        let control = ResponseControl::default();
        connection
            .websocket
            .bind_control(Some((&control, InFlightInterruptPolicy::Forward)), None);
        loop {
            let message = tokio::select! {
                biased;
                input = read(&mut link) => {
                    forward_control(&control, input?, &mut link).await?;
                    continue;
                }
                event = connection.websocket.next() => event,
            };
            let raw = match message {
                Some(Ok(Message::Text(text))) => text,
                Some(Ok(Message::Close(Some(close)))) => {
                    let mut payload = u16::from(close.code).to_be_bytes().to_vec();
                    payload.extend_from_slice(close.reason.as_bytes());
                    return send(&mut link, CLOSED, &payload).await;
                }
                _ => return Err(io::ErrorKind::ConnectionAborted.into()),
            };
            let terminal = serde_json::from_str::<Value>(&raw).ok().and_then(|value| {
                let event = websocket_event_type(&value);
                let terminal = WebSocketTerminalKind::from_event(event, &value)?;
                connection.continuation.observe(event, &value);
                Some(terminal)
            });
            match terminal {
                Some(WebSocketTerminalKind::Completed | WebSocketTerminalKind::Interrupted) => {
                    connection.websocket.next_location = Some(next);
                    if let Some(binding) = binding {
                        lease.put(*connection).await;
                        send(&mut link, EVENT, raw.as_bytes()).await?;
                        self.spawn_connect_task(idle_control(
                            control,
                            link,
                            binding,
                            self.shutdown.clone(),
                        ));
                        return Ok(());
                    }
                    connection.websocket.revoke_control();
                    lease.put(*connection).await;
                    return send(&mut link, EVENT, raw.as_bytes()).await;
                }
                Some(WebSocketTerminalKind::Incomplete) => {
                    return send(&mut link, EVENT, raw.as_bytes()).await;
                }
                Some(WebSocketTerminalKind::Failed) => {
                    send(&mut link, EVENT, raw.as_bytes()).await?;
                    let retry = tokio::time::timeout(PREPARE_TIMEOUT, read(&mut link))
                        .await
                        .map_err(|_| io::ErrorKind::TimedOut)??;
                    if retry.as_ref() != RETAIN {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    lease.put(*connection).await;
                    link.send.send(Bytes::from_static(RETAINED)).await?;
                    if let Some(binding) = binding {
                        // 等待原账号有界重试时仍由入口持有，断连后按绑定规则撤销
                        self.spawn_connect_task(idle_control(
                            control,
                            link,
                            binding,
                            self.shutdown.clone(),
                        ));
                    }
                    return Ok(());
                }
                None => send(&mut link, EVENT, raw.as_bytes()).await?,
            }
        }
    }
}

// 严格解析控制字段，拒绝重复字段造成协议解释不一致
#[derive(serde::Deserialize)]
struct Create {
    #[serde(rename = "type")]
    kind: String,
    previous_response_id: String,
    #[serde(flatten)]
    body: serde_json::Map<String, Value>,
}

#[derive(serde::Deserialize)]
struct Control {
    #[serde(rename = "type")]
    kind: String,
}

fn valid_create(
    bytes: &Bytes,
    scope: &Scope,
    connection: &super::super::pool::PooledWebSocketConnection,
) -> bool {
    if connection
        .metadata
        .max_message_bytes
        .is_some_and(|limit| bytes.len() > limit)
    {
        return false;
    }
    let Ok(Create {
        kind,
        previous_response_id,
        body,
    }) = serde_json::from_slice(bytes)
    else {
        return false;
    };
    kind == "response.create"
        && previous_response_id == scope.response_id
        && !(scope.search.is_some()
            && connection.initial_search_declared == Some(false)
            && crate::compat::declares_hosted_search(&body))
        && scope
            .deadline
            .is_none_or(|deadline| deadline > SystemTime::now())
}

async fn forward_control(
    control: &ResponseControl,
    frame: Bytes,
    link: &mut SocketLink,
) -> io::Result<()> {
    let [CONTROL, payload @ ..] = frame.as_ref() else {
        return Err(io::ErrorKind::InvalidData.into());
    };
    let text = std::str::from_utf8(payload).map_err(io::Error::other)?;
    if serde_json::from_str::<Control>(text)?.kind == "response.create" {
        return Err(io::ErrorKind::InvalidData.into());
    }
    control
        .send(text)
        .await
        .map_err(|_| io::ErrorKind::BrokenPipe)?;
    link.send.send(Bytes::from_static(CONTROL_SENT)).await
}

async fn idle_control(
    control: ResponseControl,
    mut link: SocketLink,
    _binding: Binding,
    shutdown: tokio_util::sync::CancellationToken,
) {
    loop {
        let result = tokio::select! {
            biased;
            () = shutdown.cancelled() => return,
            input = read(&mut link) => {
                let Ok(input) = input else { return };
                forward_control(&control, input, &mut link).await
            }
            output = control.receive() => {
                let Ok(output) = output else { return };
                send(&mut link, EVENT, output.as_bytes()).await
            }
        };
        if result.is_err() {
            return;
        }
    }
}
