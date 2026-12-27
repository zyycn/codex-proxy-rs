//! 插件受管上游请求与连接回调，跟踪发送状态并约束连接归属

mod sessions;

use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};

use gateway_core::{
    engine::{nested::ExecutionEffects, upstream_adapter::UpstreamAccountConnection},
    upstream::UpstreamSendState,
};
use gateway_host::outbound::{HttpRequest, ManagedWebSocket, WebSocketMessage};
use gateway_plugin_sdk::{
    ErrorCode, PluginFault,
    call::{
        host as wire,
        model::MAX_EXECUTION_PAYLOAD_BYTES,
        upstream_adapter::{self as adapter, UpstreamPathPurpose},
    },
};

use super::{denied, http::HttpCallbacks, invalid};
use crate::{RpcReply, upstream_target::UpstreamTarget};

pub(crate) use sessions::{ConnectionOwner, ConnectionPool};

#[derive(Default)]
pub(crate) struct SendWatermark(AtomicU8);

impl SendWatermark {
    pub(crate) fn observe(&self, state: UpstreamSendState) {
        self.0.fetch_max(
            match state {
                UpstreamSendState::NotSent => 0,
                UpstreamSendState::Sent => 1,
                UpstreamSendState::Ambiguous => 2,
            },
            Ordering::AcqRel,
        );
    }

    pub(crate) fn get(&self) -> UpstreamSendState {
        match self.0.load(Ordering::Acquire) {
            0 => UpstreamSendState::NotSent,
            1 => UpstreamSendState::Sent,
            _ => UpstreamSendState::Ambiguous,
        }
    }
}

pub(crate) struct ManagedUpstream {
    pub(crate) account: Arc<dyn UpstreamAccountConnection>,
    pub(crate) send_state: Arc<SendWatermark>,
    pub(crate) replay: Arc<super::replay::HttpReplay>,
    pub(crate) effects: Option<Arc<ExecutionEffects>>,
    target: Arc<UpstreamTarget>,
    socket: tokio::sync::Mutex<Option<(String, Arc<ManagedWebSocket>)>>,
    pool: Arc<ConnectionPool>,
    owner: ConnectionOwner,
    websocket_allowed: bool,
}

impl ManagedUpstream {
    pub(crate) fn new(
        account: Arc<dyn UpstreamAccountConnection>,
        target: Arc<UpstreamTarget>,
        effects: Option<Arc<ExecutionEffects>>,
        pool: Arc<ConnectionPool>,
        owner: ConnectionOwner,
        connection: Option<&str>,
        websocket_allowed: bool,
    ) -> Result<Arc<Self>, PluginFault> {
        let socket = connection
            .map(|id| pool.take(id, &owner))
            .transpose()?
            .map(|(url, socket)| (url, Arc::new(socket)));
        Ok(Arc::new(Self {
            account,
            target,
            effects,
            pool,
            owner,
            websocket_allowed,
            send_state: Arc::default(),
            replay: Arc::default(),
            socket: tokio::sync::Mutex::new(socket),
        }))
    }

    pub(crate) async fn retain_connection(&self) -> Result<String, PluginFault> {
        let (url, socket) = self.socket.lock().await.take().ok_or_else(denied)?;
        // 旧调用仍在收发时不能把同一连接交给下一次执行
        let socket = match Arc::try_unwrap(socket) {
            Ok(socket) if !socket.is_closed() => socket,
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

    async fn connection(&self) -> Result<Arc<ManagedWebSocket>, PluginFault> {
        self.socket
            .lock()
            .await
            .as_ref()
            .map(|(_, socket)| Arc::clone(socket))
            .ok_or_else(denied)
    }

    async fn remove_closed_connection(&self, connection: &Arc<ManagedWebSocket>) {
        if !connection.is_closed() {
            return;
        }
        let mut socket = self.socket.lock().await;
        // 关闭后的读取结果可能晚于下一次 open，不能移除新连接
        if socket
            .as_ref()
            .is_some_and(|(_, current)| Arc::ptr_eq(current, connection))
        {
            socket.take();
        }
    }

    fn request(
        &self,
        request: adapter::UpstreamHttpRequest,
        body: Vec<u8>,
        maximum_body_bytes: usize,
    ) -> Result<(HttpRequest, UpstreamPathPurpose), PluginFault> {
        let (target, purpose) = self.target.resolve(&request.path, &request.query)?;
        if request.headers.len() > 128 {
            return Err(invalid());
        }
        let authorization = self.account.authorization().map_err(|_| {
            PluginFault::new(
                ErrorCode::Rejected,
                "selected account authentication is unavailable",
            )
        })?;
        // 账号设置先构成基线；插件同名输入替换默认值，多值头保持原顺序
        let mut headers: Vec<_> = authorization
            .into_iter()
            .filter(|header| {
                !request
                    .headers
                    .iter()
                    .any(|(name, _)| name.eq_ignore_ascii_case(header.name()))
            })
            .map(|header| {
                let (name, value) = header.into_parts();
                (name, value.to_vec())
            })
            .collect();
        headers.extend(request.headers);
        Ok((
            HttpRequest {
                method: request.method,
                url: target.into(),
                headers,
                body,
                maximum_body_bytes,
            },
            purpose,
        ))
    }
}

pub(super) async fn dispatch(
    http: &HttpCallbacks<'_>,
    method: &str,
    params: serde_json::Value,
    payload: Vec<u8>,
) -> Result<RpcReply, PluginFault> {
    let HttpCallbacks {
        client,
        network,
        scope,
        call,
        maximum_buffered_body_bytes,
        ..
    } = *http;
    let managed = scope.upstream.as_ref().ok_or_else(denied)?;
    match method {
        adapter::HTTP_DO | adapter::HTTP_DO_STREAM => {
            let request = serde_json::from_value(params).map_err(|_| invalid())?;
            let maximum_body_bytes = http.body_limit(&payload)?;
            let (request, purpose) = managed.request(request, payload, maximum_body_bytes)?;
            http.send(
                request,
                method == adapter::HTTP_DO_STREAM,
                Some(purpose),
                scope.proxy.as_ref(),
            )
            .await
        }
        adapter::HTTP_STREAM_READ | adapter::HTTP_STREAM_CLOSE => {
            http.dispatch(
                if method == adapter::HTTP_STREAM_READ {
                    wire::HTTP_STREAM_READ
                } else {
                    wire::HTTP_STREAM_CLOSE
                },
                params,
                payload,
            )
            .await
        }
        adapter::WEBSOCKET_OPEN => {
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
            let mut socket = managed.socket.try_lock().map_err(|_| denied())?;
            if let Some((url, connection)) = socket
                .as_ref()
                .filter(|(_, connection)| !connection.is_closed())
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
            let url = request.url.clone();
            let attempt = scope.start_upstream(Some(UpstreamPathPurpose::Inference));
            let response = client
                .open_websocket(
                    request,
                    managed.account.outbound_proxy(),
                    network,
                    call.network_timeout()?,
                )
                .await;
            // 握手也已向上游发送账号身份；失败不能伪装成未出站或跳过账号反馈
            attempt.finish(
                response
                    .as_ref()
                    .map_or_else(|error| error.send_state, |_| UpstreamSendState::Sent),
            );
            let mut response = response.map_err(super::http::http_error)?;
            let headers = response.headers;
            let mut trailers = Vec::new();
            let mut payload = Vec::new();
            if let Some(body) = response.body.as_mut() {
                while let Some(chunk) = body
                    .read(wire::HTTP_CHUNK_BYTES)
                    .await
                    .map_err(super::http::http_error)?
                {
                    if payload.len() + chunk.len() > maximum_buffered_body_bytes {
                        return Err(invalid());
                    }
                    payload.extend_from_slice(&chunk);
                }
                trailers = body.take_trailers();
            }
            if let Some(connection) = response.connection {
                *socket = Some((url, Arc::new(connection)));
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
        adapter::WEBSOCKET_SEND => {
            let message: adapter::UpstreamWebSocketMessage =
                serde_json::from_value(params).map_err(|_| invalid())?;
            let message = match message.kind {
                adapter::WebSocketMessageKind::Text => {
                    WebSocketMessage::Text(String::from_utf8(payload).map_err(|_| invalid())?)
                }
                adapter::WebSocketMessageKind::Binary => WebSocketMessage::Binary(payload.into()),
            };
            let socket = managed.connection().await?;
            let attempt = scope.start_upstream(Some(UpstreamPathPurpose::Inference));
            let result = socket.send(message, call.network_timeout()?).await;
            attempt.finish(
                result
                    .as_ref()
                    .map_or_else(|error| error.send_state, |()| UpstreamSendState::Sent),
            );
            managed.remove_closed_connection(&socket).await;
            result.map_err(super::http::http_error)?;
            Ok(RpcReply {
                result: serde_json::json!({}),
                payload: vec![],
            })
        }
        adapter::WEBSOCKET_READ => {
            if params != serde_json::json!({}) || !payload.is_empty() {
                return Err(invalid());
            }
            let connection = managed.connection().await?;
            let result = connection.read(call.network_timeout()?).await;
            managed.remove_closed_connection(&connection).await;
            let result = result.map_err(super::http::http_error)?;
            let (kind, payload) = match result {
                Some(WebSocketMessage::Text(text)) => {
                    (Some(adapter::WebSocketMessageKind::Text), text.into_bytes())
                }
                Some(WebSocketMessage::Binary(bytes)) => {
                    (Some(adapter::WebSocketMessageKind::Binary), bytes.to_vec())
                }
                None => (None, vec![]),
            };
            if payload.len() > MAX_EXECUTION_PAYLOAD_BYTES {
                connection.close().await;
                managed.remove_closed_connection(&connection).await;
                return Err(PluginFault::new(
                    ErrorCode::Capacity,
                    "upstream websocket message exceeds the payload limit",
                ));
            }
            Ok(RpcReply {
                result: serde_json::to_value(adapter::UpstreamWebSocketRead {
                    eof: kind.is_none(),
                    kind,
                })
                .map_err(|_| invalid())?,
                payload,
            })
        }
        adapter::WEBSOCKET_CLOSE => {
            if params != serde_json::json!({}) || !payload.is_empty() {
                return Err(invalid());
            }
            let socket = managed.socket.lock().await.take();
            if let Some((_, socket)) = socket {
                socket.close().await;
            }
            Ok(RpcReply {
                result: serde_json::json!({}),
                payload: vec![],
            })
        }
        _ => Err(denied()),
    }
}
