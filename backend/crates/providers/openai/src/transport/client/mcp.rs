//! 在同一 OAuth 租约下建立短期媒体工具会话，向调用者交付对应的 JSON-RPC 响应

use std::{
    collections::HashSet,
    time::{Duration, Instant},
};

use bytes::Bytes;
use gateway_core::{
    error::{ProviderError, ProviderErrorKind},
    upstream::UpstreamSendState,
};
use gateway_protocol::openai::mcp::{self, CLIENT_NAME, ServerMessage};
use gateway_protocol::openai::sse::{MAX_SSE_EVENT_BUFFER_BYTES, SseEventDecoder};
use reqwest::{
    Response,
    header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderValue, USER_AGENT},
};
use serde_json::Value;

use super::AppsMcp;
use super::backend::{
    CodexBackendClient, CodexClientError, CodexClientResult, CodexTransportMetrics, EndpointBody,
    EndpointResponse, elapsed_duration_millis, http_json_upstream_error, http_version_name,
    read_capped_response_body,
};
use crate::profile::CodexWireProfile;
use crate::transport::{endpoint_url, response_meta};

const SESSION: &str = "mcp-session-id";
const VERSION: &str = "mcp-protocol-version";
const PRODUCT: &str = "x-openai-product-sku";

pub(super) fn mcp_user_agent(profile: &CodexWireProfile) -> CodexClientResult<HeaderValue> {
    Ok(HeaderValue::from_str(&format!(
        "{CLIENT_NAME}/{}",
        profile.codex_version
    ))?)
}

fn mcp_client_version<'a>(headers: &'a HeaderMap, profile: &'a CodexWireProfile) -> &'a str {
    if !profile.passthrough {
        return &profile.codex_version;
    }
    // 官方 MCP 请求只在 UA 中携带版本，三方客户端可另带 version
    headers
        .get(USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .and_then(|ua| ua.strip_prefix(CLIENT_NAME)?.strip_prefix('/'))
        .filter(|version| !version.is_empty())
        .or_else(|| {
            headers
                .get("version")
                .and_then(|v| v.to_str().ok())
                .filter(|v| !v.is_empty())
        })
        .unwrap_or(&profile.codex_version)
}

// 上游会话与进度游标只能来自本次握手，不能复用调用方的连接
pub(super) fn clear_media_transport_headers(headers: &mut HeaderMap) {
    for name in [
        SESSION,
        VERSION,
        "last-event-id",
        PRODUCT,
        gateway_protocol::peer::ROUTE_HEADER,
    ] {
        headers.remove(name);
    }
}

fn protocol_error() -> CodexClientError {
    CodexClientError::Outbound(Box::new(
        ProviderError::new(ProviderErrorKind::Protocol, UpstreamSendState::Sent)
            .with_retry_prohibited(),
    ))
}

fn control_body(message: impl serde::Serialize) -> CodexClientResult<Bytes> {
    serde_json::to_vec(&message)
        .map(Bytes::from)
        .map_err(CodexClientError::RequestBodyEncode)
}

impl CodexBackendClient {
    async fn rpc_body(
        &self,
        url: &str,
        headers: &HeaderMap,
        mut response: Response,
        id: &Value,
    ) -> CodexClientResult<Bytes> {
        if response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(gateway_protocol::http::is_event_stream)
        {
            let mut decoder = SseEventDecoder::default();
            while let Some(chunk) = response.chunk().await.map_err(CodexClientError::HttpJson)? {
                for event in decoder.push(&chunk)? {
                    match mcp::server_message(event.data.as_bytes(), id) {
                        Some(ServerMessage::Reply) => return Ok(Bytes::from(event.data)),
                        Some(ServerMessage::Elicitation(remote_id)) => {
                            // 网关没有交互窗口，不代用户提交表单或确认授权
                            let cancel = control_body(mcp::cancel_elicitation(remote_id))?;
                            self.mcp_post(url, headers, cancel).await?;
                        }
                        None => {}
                    }
                }
            }
        } else {
            let body = read_capped_response_body(response, MAX_SSE_EVENT_BUFFER_BYTES)
                .await
                .map_err(CodexClientError::HttpJson)?;
            if !body.limit_exceeded() {
                let text = body.into_string();
                if matches!(
                    mcp::server_message(text.as_bytes(), id),
                    Some(ServerMessage::Reply)
                ) {
                    return Ok(Bytes::from(text));
                }
            }
        }
        Err(protocol_error())
    }

    pub(crate) fn media_url(&self, path: &str) -> Result<url::Url, url::ParseError> {
        url::Url::parse(&endpoint_url(&self.base_url, path))
    }

    async fn mcp_post(
        &self,
        url: &str,
        headers: &HeaderMap,
        body: Bytes,
    ) -> CodexClientResult<(Response, CodexTransportMetrics)> {
        let outbound = self
            .prepare_http_request(url.to_owned(), headers.clone(), body)
            .await?;
        let started = Instant::now();
        let mut response = self
            .client
            .execute(outbound)
            .await
            .map_err(CodexClientError::HttpJson)?;
        let metrics = CodexTransportMetrics {
            upstream_headers_ms: Some(elapsed_duration_millis(started.elapsed())),
            http_version: Some(http_version_name(response.version()).to_owned()),
            ..Default::default()
        };
        if !response.status().is_success() {
            response.headers_mut().remove(SESSION);
            response.headers_mut().remove(VERSION);
            return Err(http_json_upstream_error(response, &Default::default(), metrics).await);
        }
        Ok((response, metrics))
    }

    async fn mcp_response(
        &self,
        url: &str,
        headers: &HeaderMap,
        (response, transport_metrics): (Response, CodexTransportMetrics),
        id: &Value,
    ) -> CodexClientResult<EndpointResponse> {
        let diagnostics =
            response_meta::diagnostics(Some(response.status().as_u16()), response.headers())
                .with_response_origin(Some(response.url().clone()));
        let mut response_headers = response.headers().clone();
        response_headers.remove(SESSION);
        response_headers.remove(VERSION);
        response_headers.remove(CONTENT_TYPE);
        Ok(EndpointResponse {
            body: EndpointBody::Json(self.rpc_body(url, headers, response, id).await?),
            set_cookie_headers: response_meta::set_cookie_headers(&response_headers),
            rate_limit_headers: response_meta::rate_limit_headers(&response_headers),
            response_metadata: response_meta::response_metadata(&response_headers),
            diagnostics,
            transport_metrics,
        })
    }

    async fn list_media_tools(
        &self,
        url: &str,
        headers: &HeaderMap,
        filter: &mcp::ToolFilter,
        id: &Value,
    ) -> CodexClientResult<EndpointResponse> {
        let mut tools = mcp::ToolPages::default();
        let mut cursor = None;
        let mut seen = HashSet::new();
        let mut request_id = mcp::INITIALIZE_ID;
        loop {
            request_id += 1;
            let body = control_body(mcp::list_tools(request_id, cursor))?;
            let post = self.mcp_post(url, headers, body).await?;
            let mut response = self
                .mcp_response(url, headers, post, &Value::from(request_id))
                .await?;
            let EndpointBody::Json(raw) = &response.body else {
                return Err(protocol_error());
            };
            let Some(next) = tools.read_page(raw, filter).map_err(|_| protocol_error())? else {
                response.body = EndpointBody::Json(control_body(tools.into_reply(id))?);
                return Ok(response);
            };
            if !seen.insert(next.clone()) {
                return Err(protocol_error());
            }
            cursor = Some(next);
        }
    }

    pub(super) async fn apps_mcp(
        &self,
        url: &str,
        request: AppsMcp<'_>,
        body: Bytes,
        mut headers: HeaderMap,
        profile: &CodexWireProfile,
    ) -> CodexClientResult<EndpointResponse> {
        headers.insert(
            ACCEPT,
            HeaderValue::from_static("application/json, text/event-stream"),
        );
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(PRODUCT, HeaderValue::from_static("codex"));
        let version = mcp_client_version(&headers, profile);
        let init = control_body(mcp::initialize(version))?;
        let post = self.mcp_post(url, &headers, init).await?;
        if let Some(value) = post.0.headers().get(SESSION) {
            headers.insert(SESSION, value.clone());
        }
        let result = async {
            let mut handshake = self
                .mcp_response(url, &headers, post, &Value::from(mcp::INITIALIZE_ID))
                .await?;
            let EndpointBody::Json(init) = &handshake.body else {
                return Err(protocol_error());
            };
            let version = mcp::negotiated_version(init).ok_or_else(protocol_error)?;
            headers.insert(VERSION, HeaderValue::from_str(&version)?);
            self.mcp_post(url, &headers, control_body(mcp::initialized())?)
                .await?;
            match request {
                AppsMcp::Discover(mcp::Discovery::Initialize(id), _) => {
                    let reply = mcp::initialize_reply(id, init).map_err(|_| protocol_error())?;
                    handshake.body = EndpointBody::Json(control_body(reply)?);
                    Ok(handshake)
                }
                AppsMcp::Discover(mcp::Discovery::ListTools(id), filter) => {
                    self.list_media_tools(url, &headers, filter.as_ref(), id)
                        .await
                }
                AppsMcp::Call { id, preflight } => {
                    if let Some(check) = preflight {
                        let check_id = if id == 1 { 2 } else { 1 };
                        let control = control_body(check.request(check_id))?;
                        let (response, _) = self.mcp_post(url, &headers, control).await?;
                        let reply = self
                            .rpc_body(url, &headers, response, &Value::from(check_id))
                            .await?;
                        check
                            .validate(&reply)
                            .map_err(|error| CodexClientError::Outbound(Box::new(error)))?;
                    }
                    let post = self.mcp_post(url, &headers, body).await?;
                    self.mcp_response(url, &headers, post, id).await
                }
            }
        }
        .await;
        if headers.contains_key(SESSION) {
            // 上游按需分配会话，清理失败不能触发工具重放
            let _ = self
                .client
                .delete(url)
                .headers(headers)
                .timeout(Duration::from_secs(5))
                .send()
                .await;
        }
        result
    }
}
