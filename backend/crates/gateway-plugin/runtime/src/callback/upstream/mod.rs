//! 插件受管上游请求与连接回调，跟踪发送状态并约束连接归属

mod sessions;
mod websocket;

use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};

use gateway_core::{
    engine::{nested::ExecutionEffects, upstream_adapter::UpstreamAccountConnection},
    upstream::UpstreamSendState,
};
use gateway_host::outbound::HttpRequest;
use gateway_plugin_sdk::{
    ErrorCode, PluginFault,
    call::{
        host as wire,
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
    websocket: tokio::sync::Mutex<websocket::SocketSlot>,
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
        let websocket = websocket::SocketSlot::checkout(&pool, &owner, connection)?;
        Ok(Arc::new(Self {
            account,
            target,
            effects,
            pool,
            owner,
            websocket_allowed,
            send_state: Arc::default(),
            replay: Arc::default(),
            websocket: tokio::sync::Mutex::new(websocket),
        }))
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
    let managed = http.scope.upstream.as_ref().ok_or_else(denied)?;
    match method {
        adapter::HTTP_DO | adapter::HTTP_DO_STREAM => {
            let request = serde_json::from_value(params).map_err(|_| invalid())?;
            let maximum_body_bytes = http.body_limit(&payload)?;
            let (request, purpose) = managed.request(request, payload, maximum_body_bytes)?;
            http.send(
                request,
                method == adapter::HTTP_DO_STREAM,
                Some(purpose),
                http.scope.proxy.as_ref(),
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
        adapter::WEBSOCKET_OPEN => websocket::open(http, managed, params, payload).await,
        adapter::WEBSOCKET_SEND => websocket::send(http, managed, params, payload).await,
        adapter::WEBSOCKET_READ | adapter::WEBSOCKET_CLOSE => {
            if params != serde_json::json!({}) || !payload.is_empty() {
                return Err(invalid());
            }
            if method == adapter::WEBSOCKET_READ {
                websocket::read(http, managed).await
            } else {
                managed.close_websocket().await;
                Ok(RpcReply {
                    result: serde_json::json!({}),
                    payload: vec![],
                })
            }
        }
        _ => Err(denied()),
    }
}
