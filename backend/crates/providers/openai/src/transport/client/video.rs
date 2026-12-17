//! 在同一 OAuth 租约下建立短期视频工具会话，向调用者交付对应的 JSON-RPC 响应

use std::time::{Duration, Instant};

use bytes::Bytes;
use gateway_core::{
    error::{ProviderError, ProviderErrorKind},
    upstream::UpstreamSendState,
};
use gateway_protocol::openai::VIDEO_MCP_VERSION;
use gateway_protocol::openai::sse::{MAX_SSE_EVENT_BUFFER_BYTES, SseEventDecoder};
use reqwest::{
    Response,
    header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderValue, USER_AGENT},
};
use serde::Deserialize;
use serde_json::{Value, json};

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
const MCP_CLIENT: &str = "codex-mcp-client";

pub(super) fn mcp_user_agent(profile: &CodexWireProfile) -> CodexClientResult<HeaderValue> {
    Ok(HeaderValue::from_str(&format!(
        "{MCP_CLIENT}/{}",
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
        .and_then(|ua| ua.strip_prefix(MCP_CLIENT)?.strip_prefix('/'))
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
pub(super) fn clear_video_transport_headers(headers: &mut HeaderMap) {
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

#[derive(Deserialize)]
struct Envelope {
    id: Option<Value>,
    method: Option<String>,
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
                    let Ok(message) = serde_json::from_str::<Envelope>(&event.data) else {
                        continue;
                    };
                    let Some(remote_id) = message.id else {
                        continue;
                    };
                    match message.method.as_deref() {
                        None if remote_id == *id => return Ok(Bytes::from(event.data)),
                        Some("elicitation/create") => {
                            // 网关没有交互窗口，不代用户提交表单或确认授权
                            let cancel = json!({"jsonrpc":"2.0","id":remote_id,"result":{"action":"cancel"}});
                            self.video_rpc_post(url, headers, Bytes::from(cancel.to_string()))
                                .await?;
                        }
                        _ => {}
                    }
                }
            }
        } else {
            let body = read_capped_response_body(response, MAX_SSE_EVENT_BUFFER_BYTES)
                .await
                .map_err(CodexClientError::HttpJson)?;
            if !body.limit_exceeded() {
                let text = body.into_string();
                if serde_json::from_str::<Envelope>(&text).is_ok_and(|message| {
                    message.method.is_none() && message.id.as_ref() == Some(id)
                }) {
                    return Ok(Bytes::from(text));
                }
            }
        }
        Err(protocol_error())
    }

    pub(crate) fn video_url(&self, path: &str) -> Result<url::Url, url::ParseError> {
        url::Url::parse(&endpoint_url(&self.base_url, path))
    }

    async fn video_rpc_post(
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

    pub(super) async fn call_video_tool(
        &self,
        url: &str,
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
        let init = json!({
            "jsonrpc":"2.0","id":0,"method":"initialize",
            "params":{"protocolVersion":VIDEO_MCP_VERSION,"capabilities":{"elicitation":{"form":{},"url":{}}},
                "clientInfo":{"name":MCP_CLIENT,"title":"Codex","version":version}}
        });
        let (response, _) = self
            .video_rpc_post(url, &headers, Bytes::from(init.to_string()))
            .await?;
        if let Some(value) = response.headers().get(SESSION) {
            headers.insert(SESSION, value.clone());
        }
        let result = async {
            let init = self.rpc_body(url, &headers, response, &json!(0)).await?;
            let value: Value = serde_json::from_slice(&init).map_err(|_| protocol_error())?;
            let version = value["result"]["protocolVersion"]
                .as_str()
                .filter(|version| *version == VIDEO_MCP_VERSION)
                .ok_or_else(protocol_error)?;
            headers.insert(VERSION, HeaderValue::from_str(version)?);
            self.video_rpc_post(
                url,
                &headers,
                Bytes::from_static(br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#),
            )
            .await?;
            let id = serde_json::from_slice::<Envelope>(&body)
                .map_err(|_| protocol_error())?
                .id
                .ok_or_else(protocol_error)?;
            let (response, transport_metrics) = self.video_rpc_post(url, &headers, body).await?;
            let diagnostics =
                response_meta::diagnostics(Some(response.status().as_u16()), response.headers())
                    .with_response_origin(Some(response.url().clone()));
            let mut response_headers = response.headers().clone();
            response_headers.remove(SESSION);
            response_headers.remove(VERSION);
            response_headers.remove(CONTENT_TYPE);
            Ok(EndpointResponse {
                body: EndpointBody::Json(self.rpc_body(url, &headers, response, &id).await?),
                set_cookie_headers: response_meta::set_cookie_headers(&response_headers),
                rate_limit_headers: response_meta::rate_limit_headers(&response_headers),
                response_metadata: response_meta::response_metadata(&response_headers),
                diagnostics,
                transport_metrics,
            })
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
