//! OpenAI 请求、响应与 transport 观测事实归一化

use super::*;
use crate::transport::CodexRateLimitObservation;

pub(super) fn endpoint_requested_model(
    payload: &gateway_core::operation::RawJsonPayload,
) -> Option<gateway_core::routing::PublicModelId> {
    if payload.protocol() != OPENAI_PROTOCOL {
        return None;
    }
    // 选号与观测共用模型提取，跳过编辑请求中的图片且不改写原始正文
    #[derive(Deserialize)]
    struct RequestModel {
        model: Option<Value>,
    }
    let model = serde_json::from_slice::<RequestModel>(payload.body())
        .ok()?
        .model?;
    gateway_core::routing::PublicModelId::new(model.as_str()?.to_owned()).ok()
}

/// OpenAI Responses 的观测状态完全归 Provider 所有
///
/// 每次原始 SSE/WS 事件推进状态后重新生成不可变 observation，Core 只负责携带、
/// 持久化和展示这份安全快照，不解释任何 OpenAI 协议字段
pub(super) struct OpenAiResponseObservationState {
    transport: CodexBackendTransport,
    diagnostics: CodexUpstreamDiagnostics,
    response_metadata: CodexResponseMetadata,
    metrics: CodexTransportMetrics,
    websocket_pool_decision: Option<crate::transport::WebSocketPoolDecision>,
    request_summary: Value,
    stream: bool,
    requested_service_tier: Option<String>,
    upstream_service_tier: Option<String>,
    rate_limit_headers: Vec<(String, String)>,
    quota_credits_used: bool,
    timings: ProviderResponseTimings,
    terminal: Option<OpenAiResponseTerminal>,
}

pub(super) struct OpenAiPassiveQuotaObservation {
    rate_limits: Vec<CodexRateLimitObservation>,
}

impl OpenAiPassiveQuotaObservation {
    pub(super) fn new(
        headers: Vec<(String, String)>,
        observed_at: Option<std::time::SystemTime>,
    ) -> Self {
        Self {
            rate_limits: observed_at
                .and_then(|observed_at| {
                    parse_rate_limit_headers(&headers).map(|rate_limits| {
                        CodexRateLimitObservation {
                            rate_limits,
                            observed_at,
                        }
                    })
                })
                .into_iter()
                .collect(),
        }
    }

    pub(super) fn observe(&mut self, updates: &[CodexRateLimitObservation]) {
        self.rate_limits.extend_from_slice(updates);
    }

    pub(super) fn rate_limits(&self) -> &[CodexRateLimitObservation] {
        &self.rate_limits
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum OpenAiResponseTerminal {
    Completed,
    Incomplete,
}

impl OpenAiResponseObservationState {
    pub(super) fn from_backend_response(
        response: &CodexBackendStreamingResponse,
        request: &CodexResponsesRequest,
    ) -> Self {
        let rate_limit_headers = selected_observation_headers(&response.rate_limit_headers);
        Self {
            transport: response.transport,
            diagnostics: response.diagnostics.clone(),
            response_metadata: response.response_metadata.clone(),
            metrics: response.transport_metrics.clone(),
            websocket_pool_decision: response.websocket_pool_decision,
            request_summary: openai_response_request_summary(request, response.transport),
            stream: request.stream(),
            requested_service_tier: normalize_service_tier(request.service_tier()),
            upstream_service_tier: None,
            quota_credits_used: headers_used_quota_credits(&rate_limit_headers),
            rate_limit_headers,
            timings: openai_response_timings(
                &response.transport_metrics,
                &response.response_metadata,
            ),
            terminal: None,
        }
    }

    pub(super) fn observation(
        &self,
        failure: Option<&ProviderError>,
    ) -> Option<ProviderResponseObservation> {
        // 失败快照的请求 ID 来自当前错误；连接诊断仍保持 opening 原貌，不维护第二份可变 ID
        let failure_diagnostics = failure
            .filter(|_| self.transport == CodexBackendTransport::WebSocket)
            .map(|error| {
                let mut diagnostics = self.diagnostics.clone();
                diagnostics.request_id =
                    error.upstream_request_id().map(|id| id.as_str().to_owned());
                diagnostics
            });
        let mut observation = codex_response_observation(
            self.transport,
            failure_diagnostics.as_ref().unwrap_or(&self.diagnostics),
            &self.response_metadata,
            &self.metrics,
            self.websocket_pool_decision,
            self.timings,
        )?;
        if self.transport == CodexBackendTransport::WebSocket
            && let Some(status) = failure.and_then(ProviderError::upstream_status)
        {
            observation = observation.with_status_code(status);
        }
        if let Some(metadata) = self.provider_metadata() {
            observation = observation.with_provider_metadata(metadata);
        }
        // 统计与计费采用最终发送档位；响应回显只作为独立诊断事实保留
        if let Some(service_tier) = &self.requested_service_tier {
            observation = observation.with_service_tier_if_valid(service_tier.clone());
        }
        Some(observation)
    }

    pub(super) fn observe_stream_chunk(&mut self, chunk: &[u8], started_at: Instant) -> bool {
        if chunk.is_empty() {
            return false;
        }
        insert_first_timing(&mut self.timings.first_event_ms, started_at)
    }

    pub(super) fn observe_timing_signals(
        &mut self,
        signals: ResponseEventSignals,
        started_at: Instant,
    ) -> bool {
        let mut changed = false;
        // 首字采用首响应载荷边界，真实推理与正文仍分别计时
        if signals.response_data {
            changed |= insert_first_timing(&mut self.timings.first_token_ms, started_at);
        }
        if signals.reasoning_output {
            changed |= insert_first_timing(&mut self.timings.first_reasoning_ms, started_at);
        }
        if signals.text_output {
            changed |= insert_first_timing(&mut self.timings.first_text_ms, started_at);
        }
        changed
    }

    pub(super) fn observe_upstream_service_tier(&mut self, service_tier: Option<&str>) -> bool {
        let Some(service_tier) = normalize_service_tier(service_tier) else {
            return false;
        };
        if self.upstream_service_tier.as_deref() == Some(service_tier.as_str()) {
            return false;
        }
        self.upstream_service_tier = Some(service_tier);
        true
    }

    pub(super) fn observe_upstream_response_ms(&mut self, duration_ms: Option<u64>) -> bool {
        let Some(duration_ms) = duration_ms else {
            return false;
        };
        if self.timings.upstream_response_ms == Some(duration_ms) {
            return false;
        }
        self.timings.upstream_response_ms = Some(duration_ms);
        true
    }

    pub(super) fn observe_upstream_timing_metrics(
        &mut self,
        metrics: crate::transport::protocol::responses::ResponseTimingMetrics,
    ) -> bool {
        let previous = self.timings;
        if metrics.upstream_api_overhead_ms.is_some() {
            self.timings.upstream_api_overhead_ms = metrics.upstream_api_overhead_ms;
        }
        if metrics.upstream_engine_ms.is_some() {
            self.timings.upstream_engine_ms = metrics.upstream_engine_ms;
        }
        self.timings != previous
    }

    pub(super) fn merge_rate_limit_headers(&mut self, updates: &[(String, String)]) -> bool {
        let mut changed = false;
        for (name, value) in selected_observation_headers(updates) {
            if let Some(existing) = self
                .rate_limit_headers
                .iter_mut()
                .find(|(existing_name, _)| existing_name == &name)
            {
                if existing.1 != value {
                    existing.1 = value;
                    changed = true;
                }
            } else {
                self.rate_limit_headers.push((name, value));
                changed = true;
            }
        }
        if changed {
            self.quota_credits_used = headers_used_quota_credits(&self.rate_limit_headers);
        }
        changed
    }

    pub(super) fn merge_client_header(&mut self, name: &str, value: &str) -> bool {
        let value = Bytes::copy_from_slice(value.as_bytes());
        if let Some((_, existing)) = self
            .response_metadata
            .client_headers
            .iter_mut()
            .find(|(existing_name, _)| existing_name.eq_ignore_ascii_case(name))
        {
            if *existing == value {
                return false;
            }
            *existing = value;
            return true;
        }
        self.response_metadata
            .client_headers
            .push((name.to_owned(), value));
        true
    }

    pub(super) fn mark_completed(&mut self, incomplete: bool) -> bool {
        let terminal = if incomplete {
            OpenAiResponseTerminal::Incomplete
        } else {
            OpenAiResponseTerminal::Completed
        };
        if self.terminal == Some(terminal) {
            return false;
        }
        self.terminal = Some(terminal);
        true
    }

    pub(super) fn provider_metadata(&self) -> Option<ProviderResponseMetadata> {
        let mut metadata = Map::new();
        metadata.insert("schemaVersion".to_owned(), json!(2));
        if self.transport == CodexBackendTransport::WebSocket
            && let Some(request_id) = &self.diagnostics.request_id
        {
            metadata.insert("websocketOpeningRequestId".to_owned(), json!(request_id));
        }
        metadata.insert(
            "modelsEtag".to_owned(),
            self.response_metadata
                .models_etag
                .as_ref()
                .map_or(Value::Null, |etag| Value::String(etag.clone())),
        );
        metadata.insert(
            "reasoningIncluded".to_owned(),
            Value::Bool(self.response_metadata.reasoning_included),
        );
        metadata.insert("stream".to_owned(), Value::Bool(self.stream));
        if self.quota_credits_used {
            metadata.insert("quotaCreditsUsed".to_owned(), Value::Bool(true));
        }
        metadata.insert(
            "rateLimitHeaders".to_owned(),
            json!(self.rate_limit_headers),
        );
        metadata.insert(
            "upstreamTraceHeaders".to_owned(),
            json!(selected_observation_headers(
                &self.diagnostics.trace_headers
            )),
        );
        metadata.insert("requestSummary".to_owned(), self.request_summary.clone());
        if let Some(service_tier) = &self.requested_service_tier {
            metadata.insert(
                "requestedServiceTier".to_owned(),
                Value::String(service_tier.clone()),
            );
        }
        if let Some(service_tier) = &self.upstream_service_tier {
            metadata.insert(
                "upstreamServiceTier".to_owned(),
                Value::String(service_tier.clone()),
            );
        }
        if let Some(status) = self.diagnostics.status_code {
            metadata.insert("upstreamStatus".to_owned(), json!(status));
        }
        if let Some(decision) = self.metrics.decision {
            metadata.insert(
                "transportDecision".to_owned(),
                Value::String(decision.as_str().to_owned()),
            );
        }
        if let Some(terminal) = self.terminal {
            let incomplete = terminal == OpenAiResponseTerminal::Incomplete;
            metadata.insert("completed".to_owned(), Value::Bool(!incomplete));
            metadata.insert("incomplete".to_owned(), Value::Bool(incomplete));
            metadata.insert("eventStatusCode".to_owned(), json!(200_u16));
        }
        ProviderResponseMetadata::new(serde_json::to_string(&Value::Object(metadata)).ok()?)
    }
}

pub(super) fn codex_response_observation(
    transport: CodexBackendTransport,
    diagnostics: &CodexUpstreamDiagnostics,
    response_metadata: &CodexResponseMetadata,
    metrics: &CodexTransportMetrics,
    websocket_pool_decision: Option<crate::transport::WebSocketPoolDecision>,
    timings: ProviderResponseTimings,
) -> Option<ProviderResponseObservation> {
    let mut observation = ProviderResponseObservation::new(
        UpstreamTransport::new(actual_transport_name(transport)).ok()?,
    )
    .with_timings(timings);
    if let Some(version) = metrics
        .http_version
        .as_deref()
        .and_then(UpstreamHttpVersion::parse)
    {
        observation = observation.with_http_version(version);
    }
    if let Some(decision) = websocket_pool_decision {
        observation = observation.with_websocket_pool(if decision.is_reuse() {
            WebSocketPoolKind::Reuse
        } else {
            WebSocketPoolKind::New
        });
    }
    // WebSocket opening 的 101 是成功升级事实，不是业务请求的失败 HTTP 状态
    // opening 明确拒绝仍由 `codex_error_observation` 保存真实上游状态
    if transport != CodexBackendTransport::WebSocket
        && let Some(status_code) = diagnostics.status_code
    {
        observation = observation.with_status_code(status_code);
    }
    if let Some(request_id) = diagnostics.request_id.as_deref() {
        observation = observation.with_request_id(OpaqueUpstreamValue::new(request_id.to_owned()));
    }
    let client_headers = response_metadata
        .client_headers
        .iter()
        .map(|(name, value)| ProviderResponseHeader::new(name.to_owned(), value.clone()))
        .collect();
    observation = observation.with_client_headers(client_headers);
    Some(observation)
}

pub(super) fn codex_error_observation(
    error: &CodexClientError,
) -> Option<ProviderResponseObservation> {
    let transport = error.transport()?;
    let mut observation = ProviderResponseObservation::new(
        UpstreamTransport::new(actual_transport_name(transport)).ok()?,
    );
    match error {
        CodexClientError::Upstream {
            status,
            diagnostics,
            transport,
            transport_metrics,
            ..
        }
        | CodexClientError::ErrorBodyRead {
            status,
            diagnostics,
            transport,
            transport_metrics,
            ..
        } => {
            observation = codex_response_observation(
                *transport,
                diagnostics,
                &CodexResponseMetadata::default(),
                transport_metrics,
                None,
                openai_response_timings(transport_metrics, &CodexResponseMetadata::default()),
            )?
            .with_status_code(status.as_u16());
        }
        CodexClientError::WebSocket(error) => {
            let (status, request_id) = match error.classified() {
                CodexWebSocketExchangeError::ConnectionLimitReached(failure) => {
                    (failure.explicit_status_code, failure.request_id.as_deref())
                }
                CodexWebSocketExchangeError::Upstream(upstream) => (
                    Some(upstream.status_code),
                    upstream.diagnostics.request_id.as_deref(),
                ),
                _ => return Some(observation),
            };
            if let Some(status) = status {
                observation = observation.with_status_code(status);
            }
            if let Some(request_id) = request_id {
                observation =
                    observation.with_request_id(OpaqueUpstreamValue::new(request_id.to_owned()));
            }
        }
        _ => {}
    }
    Some(observation)
}

pub(super) fn openai_response_timings(
    metrics: &CodexTransportMetrics,
    response_metadata: &CodexResponseMetadata,
) -> ProviderResponseTimings {
    ProviderResponseTimings {
        transport_decision_wait_ms: nonnegative_millis(metrics.transport_decision_wait_ms),
        connect_ms: nonnegative_millis(metrics.ws_connect_ms),
        headers_ms: nonnegative_millis(metrics.upstream_headers_ms),
        first_event_ms: nonnegative_millis(metrics.first_event_ms),
        provider_processing_ms: openai_processing_ms(response_metadata),
        ..ProviderResponseTimings::default()
    }
}

pub(super) fn openai_processing_ms(response_metadata: &CodexResponseMetadata) -> Option<u64> {
    response_metadata
        .client_headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("openai-processing-ms"))
        .and_then(|(_, value)| std::str::from_utf8(value).ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
}

pub(super) fn openai_response_request_summary(
    request: &CodexResponsesRequest,
    transport: CodexBackendTransport,
) -> Value {
    let body = request.body();
    let input = body.get("input");
    let tools = body.get("tools");
    let semantics = request.semantics(None);
    json!({
        "model": request.model(),
        "stream": request.stream(),
        "store": request.store(),
        "compact": semantics.compact,
        "requestKind": semantics.request_kind,
        "subagentKind": semantics.subagent_kind,
        "reasoningPreset": semantics.reasoning_preset,
        "transport": actual_transport_name(transport),
        "inputType": json_value_kind(input),
        "inputItemsCount": input.and_then(Value::as_array).map(Vec::len),
        "toolsType": json_value_kind(tools),
        "toolsCount": tools.and_then(Value::as_array).map(Vec::len),
        "topLevelFields": body.keys().cloned().collect::<Vec<_>>(),
        "previousResponseIdPresent": request.previous_response_id().is_some(),
        "serviceTier": request.service_tier(),
        "localTransport": {
            "useWebsocket": request.use_websocket,
            "forceHttpSse": request.force_http_sse,
        },
    })
}

pub(super) const fn json_value_kind(value: Option<&Value>) -> &'static str {
    match value {
        None => "missing",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

fn headers_used_quota_credits(headers: &[(String, String)]) -> bool {
    !headers.is_empty()
        && parse_rate_limit_headers(headers)
            .as_ref()
            .is_some_and(crate::credential::response_used_quota_credits)
}

pub(super) fn selected_observation_headers(headers: &[(String, String)]) -> Vec<(String, String)> {
    headers
        .iter()
        .filter_map(|(name, value)| selected_observation_header(name, value))
        .collect()
}

pub(super) fn selected_observation_header(name: &str, value: &str) -> Option<(String, String)> {
    let name = name.trim().to_ascii_lowercase();
    (!name.is_empty()).then(|| (name, value.to_owned()))
}

pub(super) fn insert_first_timing(target: &mut Option<u64>, started_at: Instant) -> bool {
    if target.is_some() {
        return false;
    }
    let elapsed = u64::try_from(started_at.elapsed().as_millis())
        .unwrap_or(u64::MAX)
        .max(1);
    *target = Some(elapsed);
    true
}

pub(super) async fn take_rate_limit_updates(
    updates: Option<&CodexRateLimitUpdates>,
) -> Vec<CodexRateLimitObservation> {
    let Some(updates) = updates else {
        return Vec::new();
    };
    std::mem::take(&mut *updates.lock().await)
}

pub(super) fn rate_limit_update_headers(
    updates: &[CodexRateLimitObservation],
) -> Vec<(String, String)> {
    updates
        .iter()
        .flat_map(|observation| rate_limits_to_header_pairs(&observation.rate_limits))
        .collect()
}

pub(super) fn terminal_response_is_incomplete(events: &[ProviderEvent]) -> bool {
    events
        .iter()
        .find_map(|event| {
            let wire = event.wire_event()?;
            let event_type = wire
                .event_type()
                .or_else(|| wire.data().get("type").and_then(Value::as_str));
            match event_type {
                Some("response.incomplete") => Some(true),
                Some("response.completed") => Some(
                    wire.data()
                        .pointer("/response/status")
                        .and_then(Value::as_str)
                        == Some("incomplete"),
                ),
                _ => None,
            }
        })
        .unwrap_or(false)
}

pub(super) async fn synchronize_passive_quota(
    quota: &CodexCredentialQuotaService,
    account: &ProviderAccount,
    rate_limits: &[CodexRateLimitObservation],
    request_used_quota: bool,
) {
    if rate_limits.is_empty() {
        return;
    }
    if let Err(error) = quota
        .synchronize_passive_rate_limits_with_usage(account, rate_limits, request_used_quota)
        .await
    {
        tracing::warn!(
            account_id = %account.id(),
            error = %error,
            "OpenAI passive quota synchronization failed"
        );
    }
}

pub(super) async fn synchronize_passive_quota_headers(
    quota: &CodexCredentialQuotaService,
    account: &ProviderAccount,
    headers: &[(String, String)],
    observed_at: Option<std::time::SystemTime>,
    image_endpoint: bool,
    request_used_quota: bool,
) {
    let Some(observed_at) = observed_at else {
        return;
    };
    let parsed = if image_endpoint {
        gateway_protocol::openai::events::parse_image_rate_limit_headers(headers)
    } else {
        parse_rate_limit_headers(headers)
    };
    if let Some(rate_limits) = parsed {
        synchronize_passive_quota(
            quota,
            account,
            &[CodexRateLimitObservation {
                rate_limits,
                observed_at,
            }],
            request_used_quota,
        )
        .await;
    }
}

pub(super) const fn actual_transport_name(transport: CodexBackendTransport) -> &'static str {
    match transport {
        CodexBackendTransport::HttpSse => HTTP_SSE_TRANSPORT,
        CodexBackendTransport::HttpJson => HTTP_JSON_TRANSPORT,
        CodexBackendTransport::WebSocket => WEBSOCKET_TRANSPORT,
    }
}

pub(super) fn nonnegative_millis(value: Option<i64>) -> Option<u64> {
    value.and_then(|value| u64::try_from(value).ok())
}

pub(super) fn compile_model_capabilities(
    model: &CodexCatalogModel,
    tiers: BTreeSet<gateway_protocol::request::Daybreak>,
) -> ProviderModelCapabilities {
    // 模型进入目录即可发布 Generate 能力，`supported_in_api` 仅作提示
    // 普通请求和诊断请求均以上游响应为准
    let mut capabilities = ModelCapabilities::new(
        BTreeSet::from([OperationKind::Generate, OperationKind::CountTokens]),
        None,
    )
    .with_native_generation_protocols([
        gateway_protocol::openai::OPENAI_PROTOCOL,
        gateway_protocol::anthropic::ANTHROPIC_PROTOCOL,
    ])
    .with_translated_generation_protocols([gateway_protocol::chat_completions::CHAT_PROTOCOL])
    .with_upstream_feature_validation();
    for tier in tiers {
        capabilities = capabilities.with_feature(
            gateway_core::operation::Feature::Daybreak(tier),
            gateway_core::routing::SupportLevel::Native,
        );
    }
    ProviderModelCapabilities::new(model.request_model().clone(), capabilities)
        .with_presentation(codex_model_presentation(model))
}

pub(super) fn codex_model_presentation(model: &CodexCatalogModel) -> ModelPresentation {
    let capabilities = model.capabilities();
    let reasoning_efforts = capabilities.reasoning_efforts().to_vec();
    // Codex 目录不声明默认 effort；有 medium 时对齐官方 picker 缺省，否则取首项
    let default_reasoning = reasoning_efforts
        .iter()
        .find(|effort| effort.as_str() == "medium")
        .or_else(|| reasoning_efforts.first())
        .cloned();
    let hidden = matches!(
        model.metadata().visibility(),
        Some(CodexCatalogVisibility::Hide | CodexCatalogVisibility::None)
    );

    ModelPresentation::new(
        Some(model.display_name().to_owned()),
        model.metadata().description().map(str::to_owned),
    )
    .with_reasoning(default_reasoning, reasoning_efforts)
    .with_context_window_tokens(
        model
            .limits()
            .context_window_tokens()
            .map(std::num::NonZeroU64::get),
    )
    .with_max_context_window_tokens(
        model
            .limits()
            .max_context_window_tokens()
            .map(std::num::NonZeroU64::get),
    )
    .with_image_input(capabilities.image_input() == CodexCatalogCapabilityEvidence::DeclaredNative)
    // Codex Responses 工具协议随 API 支持一并可用；只有明确不支持才关闭
    .with_agent_tools(
        capabilities.responses_api() != CodexCatalogCapabilityEvidence::DeclaredUnsupported,
        capabilities.parallel_tool_calls() == CodexCatalogCapabilityEvidence::DeclaredNative,
    )
    .with_search_tool(capabilities.web_search() == CodexCatalogCapabilityEvidence::DeclaredNative)
    .with_image_detail_original(
        capabilities.image_detail_original() == CodexCatalogCapabilityEvidence::DeclaredNative,
    )
    .with_verbosity(capabilities.verbosity() == CodexCatalogCapabilityEvidence::DeclaredNative)
    .with_service_tiers(model.metadata().service_tiers().to_vec())
    .with_hidden(hidden)
}

pub(super) fn selected_transport(
    request: &CodexResponsesRequest,
    guardian_role: Option<CodexGuardianRole>,
) -> CodexProviderTransport {
    // Codex 后台压缩和专用 sampler 使用独立 HTTP 请求，可能没有显式传输标记
    // 保留客户端的 HTTP 选择，显式 WS 和物理入站连接仍沿用原合同
    let dedicated_http = !request.use_websocket
        && !request.websocket_frame
        && request.downstream_websocket_connection_id.is_none()
        && (guardian_role.is_some_and(CodexGuardianRole::uses_sampler_transport)
            || request.semantics(None).compact);
    if request.force_http_sse || dedicated_http {
        CodexProviderTransport::HttpOnly
    } else {
        CodexProviderTransport::PreferWebSocket
    }
}

pub(super) fn apply_transport(
    request: &mut CodexResponsesRequest,
    transport: CodexProviderTransport,
) {
    match transport {
        CodexProviderTransport::HttpOnly => {
            request.force_http_sse = true;
            request.use_websocket = false;
        }
        CodexProviderTransport::PreferWebSocket => {
            request.force_http_sse = false;
            request.use_websocket = true;
        }
    }
}

pub(super) const fn transport_name(transport: CodexProviderTransport) -> &'static str {
    match transport {
        CodexProviderTransport::HttpOnly => HTTP_SSE_TRANSPORT,
        CodexProviderTransport::PreferWebSocket => WEBSOCKET_TRANSPORT,
    }
}

pub(super) const fn accepts_backend_transport(
    transport: CodexProviderTransport,
    actual: CodexBackendTransport,
) -> bool {
    match transport {
        CodexProviderTransport::HttpOnly => matches!(actual, CodexBackendTransport::HttpSse),
        CodexProviderTransport::PreferWebSocket => true,
    }
}

pub(super) fn codex_request_context<'a>(
    request: &'a CodexResponsesRequest,
    context: &'a AttemptContext,
    account: &'a ProviderAccount,
    installation_id: &'a str,
    authorization: &'a SecretString,
    cookie_header: Option<&'a SecretString>,
    account_selection: CodexAccountSelectionTelemetry<'a>,
) -> CodexRequestContext<'a> {
    CodexRequestContext {
        response_control: None,
        trace: None,
        authorization: authorization.expose_secret(),
        account_id: account.upstream_account_id(),
        request_id: context.request_id().as_str(),
        client_api_key_id: Some(context.client_api_key_ref()),
        turn_state: request.turn_state.as_deref(),
        turn_metadata: request.turn_metadata.as_deref(),
        version: request.version.as_deref(),
        codex_window_id: request.codex_window_id.as_deref(),
        parent_thread_id: request.parent_thread_id.as_deref(),
        cookie_header: cookie_header.map(ExposeSecret::expose_secret),
        installation_id: Some(installation_id),
        session_id: request.client_session_id.as_deref(),
        thread_id: request.client_thread_id.as_deref(),
        client_request_id: request.client_request_id.as_deref(),
        account_selection,
    }
}

pub(super) fn build_cookie_header(
    cookies: &[RuntimeCodexCookie],
) -> Result<Option<SecretString>, ProviderError> {
    if cookies.is_empty() {
        return Ok(None);
    }
    let mut header = String::new();
    for cookie in cookies {
        let value = cookie.value.expose_secret();
        if !valid_cookie_name(&cookie.name)
            || value.is_empty()
            || value.chars().any(char::is_control)
            || value.contains(';')
        {
            return Err(provider_error(
                ProviderErrorKind::Protocol,
                UpstreamSendState::NotSent,
            ));
        }
        if !header.is_empty() {
            header.push_str("; ");
        }
        header.push_str(&cookie.name);
        header.push('=');
        header.push_str(value);
        if header.len() > MAX_COOKIE_HEADER_BYTES {
            return Err(provider_error(
                ProviderErrorKind::Protocol,
                UpstreamSendState::NotSent,
            ));
        }
    }
    Ok(Some(SecretString::from(header)))
}

pub(super) fn valid_cookie_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 256
        && name.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

pub(super) fn map_request_error(error: CodexRequestEncodeError) -> ProviderError {
    let kind = match error {
        CodexRequestEncodeError::InvalidProtocolPayload => ProviderErrorKind::InvalidRequest,
    };
    provider_error(kind, UpstreamSendState::NotSent)
}

pub(super) fn map_selection_error(error: CredentialSelectionError) -> ProviderError {
    selection_failure(&error).with_source(error)
}

fn selection_failure(error: &CredentialSelectionError) -> ProviderError {
    let diagnostic_code = match error {
        CredentialSelectionError::InvalidCredential(_) => Some("account_credential_invalid"),
        CredentialSelectionError::RevisionConflict(_) => {
            Some("account_credential_revision_conflict")
        }
        CredentialSelectionError::Store(_) => Some("account_store_unavailable"),
        CredentialSelectionError::Coordinator(_) => Some("account_coordinator_unavailable"),
        CredentialSelectionError::CookiePolicy(_) => Some("account_cookie_policy_rejected"),
        CredentialSelectionError::PolicyUnavailable => Some("account_policy_unavailable"),
        CredentialSelectionError::PolicyFiltered => Some("account_policy_filtered"),
        _ => None,
    };
    // 这些变体只含固定文案，不格式化可能承载外部正文的其他错误
    let diagnostic = diagnostic_code.map(|code| {
        ProviderDiagnostic::new(error.to_string()).with_classification("account_selection", code)
    });
    let mapped = match error {
        CredentialSelectionError::Cancelled => {
            provider_error(ProviderErrorKind::Cancelled, UpstreamSendState::NotSent)
                .with_retry_prohibited()
        }
        CredentialSelectionError::ContinuationOwnerChanged => {
            continuation_replay_required_error("scope_unavailable")
        }
        CredentialSelectionError::SessionBound(error) => {
            selection_failure(error).with_retry_prohibited()
        }
        CredentialSelectionError::QueueRejected(error) => {
            provider_error(error.provider_kind(), UpstreamSendState::NotSent)
        }
        CredentialSelectionError::IneligibleSessionAccountTimeout(_) => provider_error(
            ProviderErrorKind::ConcurrencyQueueTimeout,
            UpstreamSendState::NotSent,
        )
        .with_client_visible_upstream_error(ClientVisibleUpstreamError::new(
            error.to_string(),
            None,
            None,
        )),
        CredentialSelectionError::CapacityUnavailable { retry_after } => {
            let error = provider_error(
                ProviderErrorKind::AccountCapacityUnavailable,
                UpstreamSendState::NotSent,
            );
            match retry_after {
                Some(retry) => error.with_retry_after(*retry),
                None => error,
            }
        }
        CredentialSelectionError::SessionPolicyRestricted => provider_error(
            ProviderErrorKind::SessionPolicyRestricted,
            UpstreamSendState::NotSent,
        )
        .with_retry_prohibited()
        .with_client_visible_upstream_error(ClientVisibleUpstreamError::new(
            "The gateway found no eligible account for this session after an upstream cyber policy rejection.",
            Some("cyber_policy".to_owned()),
            Some("invalid_request_error".to_owned()),
        )),
        CredentialSelectionError::NoEligibleCredential => provider_error(
            ProviderErrorKind::NoEligibleAccount,
            UpstreamSendState::NotSent,
        ),
        CredentialSelectionError::WebSocketUnavailable { quota_exhausted } => provider_error(
            ProviderErrorKind::NoEligibleAccount,
            UpstreamSendState::NotSent,
        )
        .with_diagnostic(
            ProviderDiagnostic::new(if *quota_exhausted {
                "WebSocket 账号额度耗尽，HTTP/SSE 账号不符合本次传输要求"
            } else {
                "请求需要上游 WebSocket，HTTP/SSE 账号不符合本次传输要求"
            })
            .with_classification("account_selection", "websocket_account_unavailable"),
        )
        .with_client_visible_upstream_error(ClientVisibleUpstreamError::new(
            if *quota_exhausted {
                "WebSocket-compatible accounts have exhausted their quota; HTTP/SSE-only accounts cannot serve this request. Enable WebSocket on an available account or use HTTP/SSE in the client."
            } else {
                "This request requires an upstream WebSocket, but no compatible account is available. Enable WebSocket on an available account or use HTTP/SSE in the client."
            },
            Some("websocket_account_unavailable".to_owned()),
            None,
        )),
        CredentialSelectionError::QuotaExhausted => provider_error(
            ProviderErrorKind::AccountPoolQuotaExhausted,
            UpstreamSendState::NotSent,
        )
        .with_diagnostic(ProviderDiagnostic::new("网关可选账号的额度均已用完")),
        CredentialSelectionError::AccountSnapshotChanged => provider_error(
            ProviderErrorKind::ProviderInfrastructureUnavailable,
            UpstreamSendState::NotSent,
        )
        .with_diagnostic(
            ProviderDiagnostic::new("OpenAI account changed repeatedly during selection")
                .with_classification("account_selection", "account_snapshot_conflict"),
        ),
        CredentialSelectionError::InvalidCredential(_)
        | CredentialSelectionError::RevisionConflict(_)
        | CredentialSelectionError::Store(_)
        | CredentialSelectionError::Coordinator(_)
        | CredentialSelectionError::CookiePolicy(_) => provider_error(
            ProviderErrorKind::ProviderInfrastructureUnavailable,
            UpstreamSendState::NotSent,
        ),
        CredentialSelectionError::PolicyRejected | CredentialSelectionError::PolicyFiltered => {
            provider_error(
                ProviderErrorKind::RequestPolicyDenied,
                UpstreamSendState::NotSent,
            )
        }
        CredentialSelectionError::PolicyUnavailable => {
            provider_error(ProviderErrorKind::Unavailable, UpstreamSendState::NotSent)
        }
    };
    match diagnostic {
        Some(diagnostic) => mapped.with_diagnostic(diagnostic),
        None => mapped,
    }
}
