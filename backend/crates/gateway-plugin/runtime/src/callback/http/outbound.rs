//! 插件受管 HTTP 回调的请求解码、执行分派与错误映射

use std::sync::Arc;

use gateway_core::upstream::UpstreamSendState;
use gateway_host::outbound::{HttpClient, HttpError, HttpErrorKind, HttpRequest, NetworkPolicy};
use gateway_plugin_sdk::{ErrorCode, PluginFault, SendState, call::host as wire};
use serde::de::DeserializeOwned;

use crate::RpcReply;
use crate::callback::{CallResources, HttpStream, admin::map_admin_error, denied, invalid};

crate::callback::dispatch::methods! {
    Do => wire::HTTP_DO,
    DoStream => wire::HTTP_DO_STREAM,
    Read => wire::HTTP_STREAM_READ,
    Close => wire::HTTP_STREAM_CLOSE,
    Account => wire::ACCOUNT_HTTP,
    Proxy => wire::PROXY_HTTP,
}

/// 回调的公共网络外层；账号鉴权只装饰请求，发送、读流和回收共用同一终端
pub(in crate::callback) struct HttpCallbacks<'a> {
    pub(in crate::callback) client: &'a HttpClient,
    pub(in crate::callback) network: &'a NetworkPolicy,
    pub(in crate::callback) accounts: &'a crate::callback::accounts::PluginAccounts,
    pub(in crate::callback) proxies: &'a crate::callback::PluginProxyPortSlot,
    pub(in crate::callback) call: &'a CallResources,
    pub(in crate::callback) maximum_buffered_body_bytes: usize,
    pub(in crate::callback) request_limits: &'a crate::callback::request_limits::RequestLimits,
}

impl HttpCallbacks<'_> {
    pub(in crate::callback) fn body_limit(&self, body: &[u8]) -> Result<usize, PluginFault> {
        // 空正文不占请求预算，也允许尚未发布设置的注册阶段执行无正文查询
        if body.is_empty() {
            return Ok(0);
        }
        self.request_limits.body_bytes(self.call)
    }

    async fn account(
        &self,
        params: serde_json::Value,
        payload: Vec<u8>,
    ) -> Result<RpcReply, PluginFault> {
        let request: wire::AccountHttpRequest = decode(params)?;
        let maximum_body_bytes = self.body_limit(&payload)?;
        let proxy = self
            .accounts
            .http_proxy(request.account_id, request.credential_revision)
            .await?;
        self.send(
            HttpRequest {
                method: request.request.method,
                url: request.request.url,
                headers: request.request.headers,
                body: payload,
                maximum_body_bytes,
            },
            true,
            None,
            proxy.as_ref(),
        )
        .await
    }

    async fn proxy(
        &self,
        params: serde_json::Value,
        payload: Vec<u8>,
    ) -> Result<RpcReply, PluginFault> {
        let request: wire::ProxyHttpRequest = decode(params)?;
        let maximum_body_bytes = self.body_limit(&payload)?;
        let proxy = self
            .proxies
            .resolve(&request.proxy_id)
            .await
            .map_err(map_admin_error)?;
        self.send(
            HttpRequest {
                method: request.request.method,
                url: request.request.url,
                headers: request.request.headers,
                body: payload,
                maximum_body_bytes,
            },
            true,
            None,
            Some(&proxy),
        )
        .await
    }

    pub(in crate::callback) async fn send(
        &self,
        request: HttpRequest,
        streaming: bool,
        upstream_purpose: Option<gateway_plugin_sdk::call::upstream_adapter::UpstreamPathPurpose>,
        proxy: Option<&gateway_core::account::OutboundProxy>,
    ) -> Result<RpcReply, PluginFault> {
        let Self {
            client,
            network,
            call,
            maximum_buffered_body_bytes,
            ..
        } = *self;
        if request.body.len() > request.maximum_body_bytes {
            return Err(crate::callback::request_limits::too_large());
        }
        let (attempt, timeout) = call.start_upstream(upstream_purpose)?;
        let response = client.open(request, proxy, network, timeout).await;
        attempt.finish_http(
            response
                .as_ref()
                .map_or_else(|error| error.send_state, |_| UpstreamSendState::Sent),
            response.as_ref().ok().map(|response| response.status),
        );
        let response = response.map_err(http_error)?;
        let mut body = response.body;
        let mut result = wire::HttpResponse {
            status: response.status,
            http_version: format!("{:?}", response.version),
            headers: response.headers,
            stream: None,
            trailers: Vec::new(),
        };
        let mut payload = Vec::new();
        if streaming {
            let id = uuid::Uuid::new_v4().to_string();
            let mut state = call.active_state().map_err(|mut fault| {
                fault.send_state = SendState::Sent;
                fault
            })?;
            if state.streams.len() >= 16 {
                return Err(sent_fault(
                    ErrorCode::Capacity,
                    "HTTP stream capacity exhausted",
                ));
            }
            state.streams.insert(
                id.clone(),
                Arc::new(HttpStream {
                    body: tokio::sync::Mutex::new(Some(body)),
                    closed: tokio::sync::watch::channel(false).0,
                }),
            );
            result.stream = Some(id);
        } else {
            while let Some(chunk) = body
                .read(wire::HTTP_CHUNK_BYTES)
                .await
                .map_err(http_error)?
            {
                if payload.len() + chunk.len() > maximum_buffered_body_bytes {
                    return Err(sent_fault(
                        ErrorCode::Capacity,
                        "HTTP body requires streaming",
                    ));
                }
                payload.extend_from_slice(&chunk);
            }
            result.trailers = body.take_trailers();
        }
        Ok(RpcReply {
            result: serde_json::to_value(result).map_err(|_| invalid())?,
            payload,
        })
    }

    pub(in crate::callback) async fn dispatch(
        &self,
        method: Method,
        params: serde_json::Value,
        payload: Vec<u8>,
    ) -> Result<RpcReply, PluginFault> {
        let call = self.call;
        match method {
            Method::Account => self.account(params, payload).await,
            Method::Proxy => self.proxy(params, payload).await,
            Method::Do | Method::DoStream => {
                let request: wire::HttpRequest = decode(params)?;
                self.send(
                    HttpRequest {
                        method: request.method,
                        url: request.url,
                        headers: request.headers,
                        maximum_body_bytes: self.body_limit(&payload)?,
                        body: payload,
                    },
                    method == Method::DoStream,
                    None,
                    call.scope.proxy.as_ref(),
                )
                .await
            }
            Method::Read => {
                if !payload.is_empty() {
                    return Err(invalid());
                }
                let request: wire::StreamRead = decode(params)?;
                let maximum = usize::try_from(request.maximum_bytes).map_err(|_| invalid())?;
                if !(1..=wire::HTTP_CHUNK_BYTES).contains(&maximum) {
                    return Err(invalid());
                }
                let stream = call
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .streams
                    .get(&request.stream)
                    .cloned()
                    .ok_or_else(denied)?;
                let mut body = stream.body.try_lock().map_err(|_| {
                    PluginFault::new(ErrorCode::Capacity, "HTTP stream already has a reader")
                })?;
                let timeout = call.timeout()?;
                let mut closed = stream.closed.subscribe();
                let result = tokio::select! {
                    biased;
                    _ = closed.wait_for(|closed| *closed) => Err(denied()),
                    result = body.as_mut().ok_or_else(denied)?.read_with_timeout(maximum, timeout) => result.map_err(http_error),
                };
                let trailers = body
                    .as_mut()
                    .map_or_else(Vec::new, |body| body.take_trailers());
                if !matches!(&result, Ok(Some(_))) {
                    body.take();
                    stream.closed.send_replace(true);
                    call.state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .streams
                        .remove(&request.stream);
                }
                let chunk = result?;
                Ok(RpcReply {
                    result: serde_json::to_value(wire::HttpStreamReadResult {
                        eof: chunk.is_none(),
                        trailers,
                    })
                    .map_err(|_| invalid())?,
                    payload: chunk.map_or_else(Vec::new, |chunk| chunk.to_vec()),
                })
            }
            Method::Close => {
                if !payload.is_empty() {
                    return Err(invalid());
                }
                let request: wire::StreamClose = decode(params)?;
                let stream = call
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .streams
                    .remove(&request.stream)
                    .ok_or_else(denied)?;
                stream.close();
                Ok(RpcReply {
                    result: serde_json::json!({}),
                    payload: vec![],
                })
            }
        }
    }
}

fn decode<T: DeserializeOwned>(value: serde_json::Value) -> Result<T, PluginFault> {
    serde_json::from_value(value).map_err(|_| invalid())
}

fn sent_fault(code: ErrorCode, message: &'static str) -> PluginFault {
    let mut error = PluginFault::new(code, message);
    error.send_state = SendState::Sent;
    error
}

pub(in crate::callback) fn http_error(error: HttpError) -> PluginFault {
    tracing::warn!(
        reason = error.reason(),
        kind = ?error.kind(),
        send_state = ?error.send_state,
        "插件受管 HTTP 请求失败"
    );
    let (code, message) = match error.kind() {
        HttpErrorKind::InvalidRequest => (ErrorCode::InvalidInput, "网络请求参数无效"),
        HttpErrorKind::AddressDenied => (
            ErrorCode::PermissionDenied,
            "目标地址被安全策略拦截，请检查宿主 DNS 或代理设置",
        ),
        HttpErrorKind::Dns => (ErrorCode::Upstream, "域名解析失败，请检查宿主 DNS"),
        HttpErrorKind::Timeout => (ErrorCode::Timeout, "网络请求超时，请稍后重试"),
        HttpErrorKind::Transport => (ErrorCode::Upstream, "无法连接目标网站，请检查网络或代理"),
        HttpErrorKind::Capacity if error.send_state == UpstreamSendState::Sent => {
            (ErrorCode::Capacity, "WebSocket 接收数据超过上限")
        }
        HttpErrorKind::Capacity => (ErrorCode::Capacity, "网络请求繁忙，请稍后重试"),
        HttpErrorKind::Response => (ErrorCode::Upstream, "目标网站响应读取失败"),
    };
    let mut fault = PluginFault::new(code, message);
    let mut details = serde_json::json!({
        "kind": error.kind(),
        "reason": error.reason(),
    });
    if let Some((actual, limit)) = error.size_limit() {
        details["actual_bytes"] = actual.into();
        details["limit_bytes"] = limit.into();
    }
    fault.details = Some(details);
    fault.send_state = crate::callback::error::send_state(error.send_state);
    fault
}
