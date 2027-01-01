//! 插件受管上游请求与连接回调，跟踪发送状态并约束连接归属

mod sessions;
mod websocket;

use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};

use gateway_core::{
    engine::upstream_adapter::UpstreamAccountConnection, upstream::UpstreamSendState,
};
use gateway_host::outbound::HttpRequest;
use gateway_plugin_sdk::{
    ErrorCode, PluginFault,
    call::upstream_adapter::{self as adapter, UpstreamPathPurpose},
};

use super::{
    denied,
    http::{self, HttpCallbacks},
    invalid,
};
use crate::{RpcReply, upstream_target::UpstreamTarget};

pub(crate) use sessions::{ConnectionOwner, ConnectionPool};

super::dispatch::methods! {
    Http => adapter::HTTP_DO,
    HttpStream => adapter::HTTP_DO_STREAM,
    HttpRead => adapter::HTTP_STREAM_READ,
    HttpClose => adapter::HTTP_STREAM_CLOSE,
    WebSocketOpen => adapter::WEBSOCKET_OPEN,
    WebSocketSend => adapter::WEBSOCKET_SEND,
    WebSocketRead => adapter::WEBSOCKET_READ,
    WebSocketClose => adapter::WEBSOCKET_CLOSE,
}

impl Method {
    pub(super) fn is_http(self) -> bool {
        matches!(
            self,
            Self::Http | Self::HttpStream | Self::HttpRead | Self::HttpClose
        )
    }
}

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
    target: Arc<UpstreamTarget>,
    websocket: tokio::sync::Mutex<websocket::SocketSlot>,
    pool: Arc<ConnectionPool>,
    owner: ConnectionOwner,
    websocket_allowed: bool,
}

impl ManagedUpstream {
    pub(crate) fn new(
        account: Arc<dyn UpstreamAccountConnection>,
        target: Arc<UpstreamTarget>,
        pool: Arc<ConnectionPool>,
        owner: ConnectionOwner,
        connection: Option<&str>,
        websocket_allowed: bool,
    ) -> Result<Arc<Self>, PluginFault> {
        let websocket = websocket::SocketSlot::checkout(&pool, &owner, connection)?;
        Ok(Arc::new(Self {
            account,
            target,
            pool,
            owner,
            websocket_allowed,
            send_state: Arc::default(),
            replay: Arc::default(),
            websocket: tokio::sync::Mutex::new(websocket),
        }))
    }

    fn ensure_outbound(&self) -> Result<(), PluginFault> {
        self.account.ensure_outbound().map_err(|_| denied())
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
    method: Method,
    params: serde_json::Value,
    payload: Vec<u8>,
) -> Result<RpcReply, PluginFault> {
    let managed = http.call.scope.upstream.as_ref().ok_or_else(denied)?;
    match method {
        Method::Http | Method::HttpStream => {
            let request = serde_json::from_value(params).map_err(|_| invalid())?;
            let maximum_body_bytes = http.body_limit(&payload)?;
            let (request, purpose) = managed.request(request, payload, maximum_body_bytes)?;
            managed.ensure_outbound()?;
            http.send(
                request,
                method == Method::HttpStream,
                Some(purpose),
                http.call.scope.proxy.as_ref(),
            )
            .await
        }
        Method::HttpRead | Method::HttpClose => {
            http.dispatch(
                if method == Method::HttpRead {
                    http::Method::Read
                } else {
                    http::Method::Close
                },
                params,
                payload,
            )
            .await
        }
        Method::WebSocketOpen => websocket::open(http, managed, params, payload).await,
        Method::WebSocketSend => websocket::send(http, managed, params, payload).await,
        Method::WebSocketRead | Method::WebSocketClose => {
            if params != serde_json::json!({}) || !payload.is_empty() {
                return Err(invalid());
            }
            if method == Method::WebSocketRead {
                websocket::read(http, managed).await
            } else {
                managed.close_websocket().await;
                Ok(RpcReply {
                    result: serde_json::json!({}),
                    payload: vec![],
                })
            }
        }
    }
}
