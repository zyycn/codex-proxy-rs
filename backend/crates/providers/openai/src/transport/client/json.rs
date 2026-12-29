//! 独立端点的 JSON 请求、共享请求头收尾及响应传输

use std::time::Instant;

use bytes::Bytes;
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderValue, USER_AGENT};

use super::backend::{
    CodexBackendClient, CodexClientError, CodexClientResult, CodexRequestContext,
    CodexTransportMetrics, EndpointBody, EndpointResponse, elapsed_duration_millis,
    http_version_name,
};

use super::super::{
    correlation::CorrelationScope, endpoints::endpoint_url,
    headers::insert_optional_protocol_header, response_meta,
};

/// 需要上游信息的准入检查在当前 MCP 会话内完成，策略由 Provider 持有
pub(crate) trait McpPreflight: Sync {
    fn request(&self, id: i64) -> serde_json::Value;
    fn validate(&self, body: &[u8]) -> Result<(), gateway_core::error::ProviderError>;
}

pub(crate) enum AppsMcp<'a> {
    Discover(
        &'a gateway_protocol::openai::mcp::Discovery,
        Box<gateway_protocol::openai::mcp::ToolFilter>,
    ),
    Call {
        id: &'a serde_json::Value,
        preflight: Option<&'a dyn McpPreflight>,
    },
}

pub(crate) enum JsonEndpoint<'a> {
    Native(&'a str),
    MediaFile(&'a str),
    AppsMcp(&'a str, AppsMcp<'a>),
}

pub(super) enum EndpointMode {
    Native { stream: bool },
    MediaFile,
    Transcription,
}

impl CodexBackendClient {
    /// 向固定 Provider 端点发送 JSON，仅启用隐私规则时解码请求正文
    pub(crate) async fn post_raw_json(
        &self,
        endpoint: JsonEndpoint<'_>,
        body: Bytes,
        passthrough_headers: &reqwest::header::HeaderMap,
        image_turn_id: Option<&str>,
        stream: bool,
        context: CodexRequestContext<'_>,
    ) -> CodexClientResult<EndpointResponse> {
        let profile = self.profile.snapshot();
        let mut headers = self.model_request_headers(&profile, context)?;
        // 先按端点选用官方身份，再合并透传头和插件的显式改写
        let endpoint_path = match endpoint {
            JsonEndpoint::Native(path) => path,
            JsonEndpoint::MediaFile(path) => {
                for name in ["version", "user-agent", "originator"] {
                    headers.remove(name);
                }
                path
            }
            JsonEndpoint::AppsMcp(path, _) => {
                headers.remove("version");
                if !profile.passthrough {
                    headers.insert(USER_AGENT, super::mcp::mcp_user_agent(&profile)?);
                }
                path
            }
        };
        let scope = CorrelationScope::for_request(&context);
        let mut body = if endpoint_path == super::super::endpoints::CODEX_ALPHA_SEARCH_PATH {
            super::super::correlation::scope_search_body(body, scope)
        } else {
            body
        };
        // Provider 端点以 Codex 路径标识；API Key 在自己的 API 前缀下使用对应相对路径
        let endpoint_path = if self.protocol == super::backend::OpenAiUpstreamProtocol::ResponsesApi
        {
            endpoint_path
                .strip_prefix("/codex")
                .unwrap_or(endpoint_path)
        } else {
            endpoint_path
        };
        super::super::headers::append_passthrough_headers(
            &mut headers,
            passthrough_headers,
            &profile,
        );
        self.finish_endpoint_headers(
            &mut headers,
            HeaderValue::from_static("application/json"),
            image_turn_id,
            context,
        )?;
        let url = endpoint_url(&self.base_url, endpoint_path);
        if !matches!(endpoint, JsonEndpoint::Native(_)) {
            super::mcp::clear_media_transport_headers(&mut headers);
            if let JsonEndpoint::AppsMcp(_, request) = endpoint {
                return self.apps_mcp(&url, request, body, headers, &profile).await;
            }
        }
        self.apply_json_privacy(&mut body, &mut headers)?;

        let outbound = self.prepare_http_request(url, headers, body).await?;
        let mode = if matches!(endpoint, JsonEndpoint::Native(_)) {
            EndpointMode::Native { stream }
        } else {
            EndpointMode::MediaFile
        };
        self.send_endpoint(outbound, mode, context).await
    }

    /// JSON 正文和最终请求头按同一规则顺序处理一次，未修改的正文保留原始字节
    pub(super) fn apply_json_privacy(
        &self,
        body: &mut Bytes,
        headers: &mut HeaderMap,
    ) -> CodexClientResult<()> {
        if self.privacy.is_none() {
            return Ok(());
        }
        let mut value: serde_json::Value =
            serde_json::from_slice(body).map_err(CodexClientError::RequestBodyEncode)?;
        let mut projection = gateway_core::settings::privacy::PrivacyProjection::default();
        self.apply_privacy(&mut value, headers, Some(&mut projection))?;
        if let Some(restore) = projection.restore {
            let edited = serde_json::to_vec(&value).map_err(CodexClientError::RequestBodyEncode)?;
            restore(&mut value);
            // 多步改写可能互相抵消，保留未变化的原始空白及重复字段
            if !matches_encoded_json(&value, &edited) {
                *body = Bytes::from(edited);
            }
        }
        Ok(())
    }

    pub(crate) fn endpoint_origin(&self, path: &str) -> Result<url::Url, url::ParseError> {
        url::Url::parse(&endpoint_url(&self.base_url, path))
    }

    pub(super) fn finish_endpoint_headers(
        &self,
        headers: &mut HeaderMap,
        content_type: HeaderValue,
        image_turn_id: Option<&str>,
        context: CodexRequestContext<'_>,
    ) -> CodexClientResult<()> {
        // 独立端点没有 Responses 原连接归属，续接状态不能跨账号继承
        // turn metadata 随后仅使用当前 lease 已处理的值
        headers.remove("x-codex-turn-state");
        headers.remove("x-codex-turn-metadata");
        headers.insert(CONTENT_TYPE, content_type);
        insert_optional_protocol_header(headers, "x-codex-image-turn-id", image_turn_id);
        insert_optional_protocol_header(headers, "x-codex-turn-metadata", context.turn_metadata);
        self.append_middleware_headers(headers)?;
        super::super::correlation::scope_headers(headers, CorrelationScope::for_request(&context));
        Ok(())
    }

    pub(super) async fn send_endpoint(
        &self,
        outbound: reqwest::Request,
        mode: EndpointMode,
        context: CodexRequestContext<'_>,
    ) -> CodexClientResult<EndpointResponse> {
        let stream = matches!(mode, EndpointMode::Native { stream: true });
        let transport = if stream { "http_sse" } else { "http_json" };
        let trace = context
            .trace
            .cloned()
            .unwrap_or_default()
            .exchange(transport);
        trace.headers(
            "upstream.request.headers",
            serde_json::json!({"method": outbound.method().as_str(), "transport": transport}),
            outbound
                .headers()
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_bytes())),
        );
        trace.capture_request(
            "upstream.request.body",
            outbound
                .body()
                .and_then(reqwest::Body::as_bytes)
                .unwrap_or_default(),
        );
        let headers_started_at = Instant::now();
        let response = if matches!(mode, EndpointMode::MediaFile) {
            self.client.execute(outbound).await
        } else {
            super::encoding::execute(&self.client, outbound).await
        }
        .map_err(CodexClientError::HttpJson)?;
        let upstream_headers_ms = elapsed_duration_millis(headers_started_at.elapsed());
        let http_version = http_version_name(response.version()).to_owned();
        let status = response.status();
        trace.headers(
            "upstream.response.headers",
            serde_json::json!({
                "status": status.as_u16(), "httpVersion": http_version,
                "headersMs": upstream_headers_ms,
            }),
            response
                .headers()
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_bytes())),
        );
        let transport_metrics = CodexTransportMetrics {
            upstream_headers_ms: Some(upstream_headers_ms),
            http_version: Some(http_version),
            ..CodexTransportMetrics::default()
        };

        if !status.is_success() {
            return Err(super::backend::http_json_upstream_error(
                response,
                &trace,
                transport_metrics,
            )
            .await);
        }

        let diagnostics = response_meta::diagnostics(Some(status.as_u16()), response.headers())
            .with_response_origin(Some(response.url().clone()));
        let set_cookie_headers = response_meta::set_cookie_headers(response.headers());
        let rate_limit_headers = response_meta::rate_limit_headers(response.headers());
        let passthrough = matches!(mode, EndpointMode::Transcription);
        let response_metadata = if passthrough {
            response_meta::raw_response_metadata(response.headers())
        } else {
            response_meta::response_metadata(response.headers())
        };
        let media = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok());
        let raw = passthrough
            && media.is_some_and(|value| {
                !value
                    .split(';')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .eq_ignore_ascii_case("application/json")
            });
        let body = if stream && media.is_some_and(gateway_protocol::http::is_event_stream) {
            EndpointBody::Sse(super::stream::http_sse_stream(response, trace, None))
        } else {
            let bytes = response.bytes().await.map_err(CodexClientError::HttpJson)?;
            trace.capture("upstream.response.body", &bytes);
            if raw {
                EndpointBody::Raw(bytes)
            } else {
                EndpointBody::Json(bytes)
            }
        };
        Ok(EndpointResponse {
            body,
            set_cookie_headers,
            rate_limit_headers,
            diagnostics,
            response_metadata,
            transport_metrics,
        })
    }
}

/// 对照已编码的结果，不为原始图片或媒体请求再分配一份完整正文
fn matches_encoded_json(original: &serde_json::Value, encoded: &[u8]) -> bool {
    struct Compare<'a>(&'a [u8]);
    impl std::io::Write for Compare<'_> {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self
                .0
                .strip_prefix(bytes)
                .ok_or_else(|| std::io::Error::other("JSON differs"))?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let mut writer = Compare(encoded);
    serde_json::to_writer(&mut writer, original).is_ok() && writer.0.is_empty()
}
