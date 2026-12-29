//! 本次受管 WebSocket 的独占续接、收发和显式释放

use std::sync::Arc;

use gateway_core::upstream::UpstreamSendState;
use gateway_host::outbound::{ManagedWebSocket, WebSocketMessage};
use gateway_plugin_sdk::{
    ErrorCode, PluginFault,
    call::{
        host as wire,
        upstream_adapter::{self as adapter, UpstreamPathPurpose},
    },
};
use serde_json::{Value, json};

use super::{ConnectionOwner, ConnectionPool, ManagedUpstream};
use crate::{
    RpcReply,
    callback::{
        CallResources, denied, error,
        http::{HttpCallbacks, http_error},
        invalid,
    },
};

#[derive(Default)]
pub(super) struct SocketSlot {
    socket: Option<(String, Arc<ManagedWebSocket>)>,
    // 续接原连接已经断开时仍保留这一约束，只有显式 close 才能重新握手
    resumed: bool,
}

impl SocketSlot {
    pub(super) fn checkout(
        pool: &ConnectionPool,
        owner: &ConnectionOwner,
        connection: Option<&str>,
    ) -> Result<Self, PluginFault> {
        let Some(id) = connection else {
            return Ok(Self::default());
        };
        Ok(Self {
            resumed: true,
            socket: pool
                .take(id, owner)?
                .map(|(url, socket)| (url, Arc::new(socket))),
        })
    }
}

impl ManagedUpstream {
    pub(crate) async fn retain_connection(&self) -> Result<String, PluginFault> {
        let (url, socket) = self
            .websocket
            .lock()
            .await
            .socket
            .take()
            .ok_or_else(denied)?;
        // 旧调用仍在收发时不能把同一连接交给下一次执行
        let socket = match Arc::try_unwrap(socket) {
            // 终态与上游关闭可能同时到达，成功结果仍可发布，下一轮明确报告原连接失效
            Ok(socket)
                if !socket.is_closed() || self.send_state.get() == UpstreamSendState::Sent =>
            {
                socket
            }
            Ok(_) => return Err(denied()),
            Err(socket) => {
                socket.close().await;
                return Err(PluginFault::new(
                    ErrorCode::Conflict,
                    "upstream connection is still in use",
                ));
            }
        };
        self.pool.put(self.owner.clone(), (url, socket))
    }

    pub(super) async fn close_websocket(&self) {
        let slot = std::mem::take(&mut *self.websocket.lock().await);
        if let Some((_, socket)) = slot.socket {
            socket.close().await;
        }
    }

    fn connection_lost(&self, call: &CallResources) -> PluginFault {
        let mut fault = PluginFault::new(
            ErrorCode::Rejected,
            "upstream continuation connection is unavailable",
        );
        fault.send_state = error::send_state(call.recovery_send_state(&self.send_state));
        fault.details = Some(json!({ "reason": adapter::CONTINUATION_CONNECTION_UNAVAILABLE }));
        fault
    }
}

pub(super) async fn open(
    http: &HttpCallbacks<'_>,
    managed: &ManagedUpstream,
    params: Value,
    payload: Vec<u8>,
) -> Result<RpcReply, PluginFault> {
    let HttpCallbacks {
        client,
        network,
        call,
        maximum_buffered_body_bytes,
        ..
    } = *http;
    if !payload.is_empty() || !managed.websocket_allowed {
        return Err(denied());
    }
    let request: adapter::UpstreamWebSocketRequest =
        serde_json::from_value(params).map_err(|_| invalid())?;
    let (request, purpose) = managed.request(
        adapter::UpstreamHttpRequest {
            method: "GET".into(),
            path: request.path,
            query: request.query,
            headers: request.headers,
        },
        vec![],
        0,
    )?;
    if purpose != UpstreamPathPurpose::Inference {
        return Err(denied());
    }

    let mut slot = managed.websocket.try_lock().map_err(|_| denied())?;
    if let Some((url, connection)) = slot.socket.as_ref()
        && !connection.is_closed()
    {
        if *url != request.url {
            return Err(denied());
        }
        return Ok(RpcReply {
            result: serde_json::to_value(wire::HttpResponse {
                status: 101,
                http_version: format!("{:?}", connection.handshake_version()),
                headers: connection.handshake_headers().to_vec(),
                stream: None,
                trailers: Vec::new(),
            })
            .map_err(|_| invalid())?,
            payload: vec![],
        });
    }
    if slot.resumed {
        return Err(managed.connection_lost(call));
    }
    let url = request.url.clone();
    let timeout = call.network_timeout()?;
    let attempt = call.start_upstream(Some(UpstreamPathPurpose::Inference))?;
    let response = client
        .open_websocket(request, managed.account.outbound_proxy(), network, timeout)
        .await;
    // 握手也已向上游发送账号身份；失败不能伪装成未出站或跳过账号反馈
    attempt.finish(
        response
            .as_ref()
            .map_or_else(|error| error.send_state, |_| UpstreamSendState::Sent),
    );
    let mut response = response.map_err(http_error)?;
    let headers = response.headers;
    let mut trailers = Vec::new();
    let mut payload = Vec::new();
    if let Some(body) = response.body.as_mut() {
        while let Some(chunk) = body
            .read(wire::HTTP_CHUNK_BYTES)
            .await
            .map_err(http_error)?
        {
            if payload.len() + chunk.len() > maximum_buffered_body_bytes {
                return Err(invalid());
            }
            payload.extend_from_slice(&chunk);
        }
        trailers = body.take_trailers();
    }
    if let Some(connection) = response.connection {
        slot.socket = Some((url, Arc::new(connection)));
    }
    Ok(RpcReply {
        result: serde_json::to_value(wire::HttpResponse {
            status: response.status,
            http_version: format!("{:?}", response.version),
            headers,
            stream: None,
            trailers,
        })
        .map_err(|_| invalid())?,
        payload,
    })
}

pub(super) async fn send(
    http: &HttpCallbacks<'_>,
    managed: &ManagedUpstream,
    params: Value,
    payload: Vec<u8>,
) -> Result<RpcReply, PluginFault> {
    let message: adapter::UpstreamWebSocketMessage =
        serde_json::from_value(params).map_err(|_| invalid())?;
    let (connection, resumed) = {
        let slot = managed.websocket.lock().await;
        match &slot.socket {
            Some((_, socket)) => (Arc::clone(socket), slot.resumed),
            None if slot.resumed => return Err(managed.connection_lost(http.call)),
            None => return Err(denied()),
        }
    };
    if resumed && connection.is_closed() {
        return Err(managed.connection_lost(http.call));
    }
    let limit = http.body_limit(&payload)?;
    if payload.len() > limit {
        let mut fault = PluginFault::new(
            ErrorCode::InvalidInput,
            "WebSocket message exceeds the configured request limit",
        );
        fault.details = Some(json!({
            "kind": "invalid_request",
            "reason": "websocket_message_too_large",
            "actual_bytes": payload.len(),
            "limit_bytes": limit,
        }));
        return Err(fault);
    }
    let message = match message.kind {
        adapter::WebSocketMessageKind::Text => {
            WebSocketMessage::Text(String::from_utf8(payload).map_err(|_| invalid())?)
        }
        adapter::WebSocketMessageKind::Binary => WebSocketMessage::Binary(payload.into()),
    };
    let timeout = http.call.network_timeout()?;
    let attempt = http
        .call
        .start_upstream(Some(UpstreamPathPurpose::Inference))?;
    let result = connection.send(message, timeout).await;
    attempt.finish(
        result
            .as_ref()
            .map_or_else(|error| error.send_state, |()| UpstreamSendState::Sent),
    );
    if let Err(error) = result {
        if resumed && error.send_state == UpstreamSendState::NotSent && connection.is_closed() {
            return Err(managed.connection_lost(http.call));
        }
        return Err(http_error(error));
    }
    Ok(RpcReply {
        result: json!({}),
        payload: vec![],
    })
}

pub(super) async fn read(
    http: &HttpCallbacks<'_>,
    managed: &ManagedUpstream,
) -> Result<RpcReply, PluginFault> {
    let connection = managed
        .websocket
        .lock()
        .await
        .socket
        .as_ref()
        .map(|(_, socket)| Arc::clone(socket))
        .ok_or_else(denied)?;
    let result = connection.read(http.call.network_timeout()?).await;
    // 即使网络已经关闭也先交付所有已接收的消息，旧读取不得移除重开的连接
    if !matches!(result, Ok(Some(_))) {
        let mut slot = managed.websocket.lock().await;
        if slot
            .socket
            .as_ref()
            .is_some_and(|(_, current)| Arc::ptr_eq(current, &connection))
        {
            slot.socket.take();
        }
    }
    let result = result.map_err(http_error)?;
    let (kind, payload) = match result {
        Some(WebSocketMessage::Text(text)) => {
            (Some(adapter::WebSocketMessageKind::Text), text.into_bytes())
        }
        Some(WebSocketMessage::Binary(bytes)) => {
            (Some(adapter::WebSocketMessageKind::Binary), bytes.to_vec())
        }
        None => (None, vec![]),
    };
    Ok(RpcReply {
        result: serde_json::to_value(adapter::UpstreamWebSocketRead {
            eof: kind.is_none(),
            kind,
        })
        .map_err(|_| invalid())?,
        payload,
    })
}
