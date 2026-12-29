//! Codex Skydive 语音通话端点的账号级透明 HTTP 传输

use std::time::Instant;

use bytes::Bytes;
use gateway_core::operation::ProviderHttpHeader;
use gateway_protocol::http::is_transport_managed_request_header;
use reqwest::{
    Method,
    header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, USER_AGENT},
};

use crate::compat::is_non_codex_request_header;

use super::super::{
    correlation::CorrelationScope,
    diagnostics::CodexUpstreamDiagnostics,
    endpoints::origin_endpoint_url,
    headers::{apply_routing_headers, insert_optional_header, is_managed_identity_header},
    response_meta::{self, CodexResponseMetadata},
};
use super::backend::{
    CodexBackendClient, CodexClientError, CodexClientResult, CodexRequestContext,
    CodexTransportMetrics, OpenAiUpstreamProtocol, elapsed_duration_millis, http_version_name,
};

/// Skydive 端点的账号级 HTTP 响应
#[derive(Debug)]
pub(crate) struct CodexSkydiveHttpResponse {
    pub body: Bytes,
    pub response_metadata: CodexResponseMetadata,
    pub set_cookie_headers: Vec<String>,
    pub rate_limit_headers: Vec<(String, String)>,
    pub diagnostics: CodexUpstreamDiagnostics,
    pub transport_metrics: CodexTransportMetrics,
}

impl CodexBackendClient {
    /// 保留当前 `base_url` 的协议、主机、端口与前置反代前缀构造根路径端点 URL
    pub(crate) fn root_endpoint_origin(&self, root_path: &str) -> Option<url::Url> {
        let url = origin_endpoint_url(&self.base_url, root_path)?;
        url::Url::parse(&url).ok()
    }

    fn append_skydive_client_headers(
        &self,
        headers: &mut HeaderMap,
        profile: &crate::profile::CodexWireProfile,
        context: CodexRequestContext<'_>,
        extra_protocol_headers: &[ProviderHttpHeader],
    ) -> CodexClientResult<()> {
        let fedramp_managed = headers.contains_key("x-openai-fedramp");
        for header in extra_protocol_headers {
            let name = HeaderName::from_bytes(header.name().as_bytes())?;
            if is_managed_identity_header(name.as_str())
                || is_transport_managed_request_header(name.as_str())
                || is_non_codex_request_header(name.as_str())
                || (!profile.passthrough && matches!(name.as_str(), "originator" | "version"))
                || (fedramp_managed && name == "x-openai-fedramp")
                || matches!(name.as_str(), "x-codex-routing-hint" | "x-codex-turn-state")
            {
                continue;
            }
            if name == USER_AGENT {
                let valid = std::str::from_utf8(header.value())
                    .ok()
                    .is_some_and(|ua| !ua.trim().is_empty());
                if valid {
                    headers.insert(USER_AGENT, HeaderValue::from_bytes(header.value())?);
                }
                continue;
            }
            let value = if name == "x-codex-turn-metadata" {
                let Some(value) = context
                    .installation_id
                    .zip(std::str::from_utf8(header.value()).ok())
                    .and_then(|(installation_id, raw)| {
                        super::super::request::scope_turn_metadata(
                            raw,
                            installation_id,
                            super::super::request::RequestAccountScope::Different,
                        )
                    })
                else {
                    continue;
                };
                HeaderValue::from_str(&value)?
            } else {
                HeaderValue::from_bytes(header.value())?
            };
            headers.append(name, value);
        }
        Ok(())
    }

    fn finalize_skydive_request(
        &self,
        headers: &mut HeaderMap,
        json_body: Option<&mut Bytes>,
        profile: &crate::profile::CodexWireProfile,
        context: CodexRequestContext<'_>,
    ) -> CodexClientResult<()> {
        self.append_middleware_headers(headers)?;
        super::super::correlation::scope_headers(
            headers,
            context.correlation_scope.or_else(|| {
                context
                    .installation_id
                    .map(CorrelationScope::AccountInstallation)
            }),
        );
        if let Some(body) = json_body {
            self.apply_json_privacy(body, headers)?;
        } else {
            self.apply_header_privacy(headers)?;
        }
        let has_user_agent = headers
            .get(USER_AGENT)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| !value.trim().is_empty());
        if !has_user_agent {
            headers.insert(USER_AGENT, HeaderValue::from_str(&profile.user_agent())?);
        }
        Ok(())
    }

    /// Skydive 不注入 Codex 推理专属的 `originator` 与 `version`
    #[expect(clippy::too_many_arguments)]
    pub(crate) async fn prepare_skydive_chatgpt_request(
        &self,
        method: Method,
        mut url: String,
        query: Option<&str>,
        content_type: Option<&str>,
        extra_protocol_headers: &[ProviderHttpHeader],
        mut body: Bytes,
        feedback: bool,
        context: CodexRequestContext<'_>,
    ) -> CodexClientResult<reqwest::Request> {
        if let Some(query) = query {
            url.push('?');
            url.push_str(query);
        }
        let profile = self.profile.snapshot();
        let mut headers = HeaderMap::new();
        apply_routing_headers(&mut headers, &profile)?;
        let (account_id, cookie_header) = match self.protocol {
            OpenAiUpstreamProtocol::Codex => (context.account_id, context.cookie_header),
            OpenAiUpstreamProtocol::ResponsesApi | OpenAiUpstreamProtocol::MessagesApi => {
                (None, None)
            }
        };
        headers.insert(AUTHORIZATION, HeaderValue::from_str(context.authorization)?);
        insert_optional_header(&mut headers, "chatgpt-account-id", account_id)?;
        let mut headers = self.with_account_headers(headers, cookie_header)?;
        self.append_skydive_client_headers(
            &mut headers,
            &profile,
            context,
            extra_protocol_headers,
        )?;
        if let Some(content_type) = content_type {
            headers.insert(CONTENT_TYPE, HeaderValue::from_str(content_type)?);
        }
        let json_body = (feedback && !body.is_empty()).then_some(&mut body);
        self.finalize_skydive_request(&mut headers, json_body, &profile, context)?;
        self.prepare_http_request_with_method(method, url, headers, body)
            .await
    }

    /// Statsig 域仅使用 `X-OpenAI-Authorization` 传递账号令牌，不跨主机附带 `chatgpt.com` Cookie
    pub(crate) async fn prepare_skydive_statsig_request(
        &self,
        mut url: String,
        query: Option<&str>,
        extra_protocol_headers: &[ProviderHttpHeader],
        mut body: Bytes,
        context: CodexRequestContext<'_>,
    ) -> CodexClientResult<reqwest::Request> {
        if let Some(query) = query {
            url.push('?');
            url.push_str(query);
        }
        let profile = self.profile.snapshot();
        let mut headers = HeaderMap::new();
        self.append_skydive_client_headers(
            &mut headers,
            &profile,
            context,
            extra_protocol_headers,
        )?;
        headers.remove("x-openai-fedramp");
        headers.insert(
            HeaderName::from_static("x-openai-authorization"),
            HeaderValue::from_str(context.authorization)?,
        );
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        self.finalize_skydive_request(&mut headers, Some(&mut body), &profile, context)?;
        self.prepare_http_request_with_method(Method::POST, url, headers, body)
            .await
    }

    pub(crate) async fn execute_skydive_http(
        &self,
        outbound: reqwest::Request,
        context: CodexRequestContext<'_>,
        on_status: impl FnOnce(reqwest::StatusCode),
    ) -> CodexClientResult<CodexSkydiveHttpResponse> {
        let trace = context
            .trace
            .cloned()
            .unwrap_or_default()
            .exchange("http_json");
        let client = self.http_opening_client()?;
        trace.headers(
            "upstream.request.headers",
            serde_json::json!({"method": outbound.method().as_str(), "transport": "http_json"}),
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
        let response = super::encoding::execute(&client, outbound)
            .await
            .map_err(CodexClientError::HttpJson)?;
        let upstream_headers_ms = elapsed_duration_millis(headers_started_at.elapsed());
        let http_version = http_version_name(response.version()).to_owned();
        let status = response.status();
        trace.headers(
            "upstream.response.headers",
            serde_json::json!({
                "status": status.as_u16(),
                "httpVersion": http_version,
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

        on_status(status);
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
        let response_metadata = response_meta::raw_response_metadata(response.headers());
        let body = response.bytes().await.map_err(CodexClientError::HttpJson)?;
        trace.capture("upstream.response.body", &body);
        Ok(CodexSkydiveHttpResponse {
            body,
            response_metadata,
            set_cookie_headers,
            rate_limit_headers,
            diagnostics,
            transport_metrics,
        })
    }
}
