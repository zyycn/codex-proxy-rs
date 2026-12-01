//! 观察 Grok Responses 原生 SSE，保留原始帧并提取计量与生命周期事实

use gateway_core::error::{
    ClientVisibleUpstreamError, OpaqueUpstreamValue, ProviderDiagnostic, ProviderError,
    ProviderErrorKind,
};
use gateway_core::event::{
    FinishReason, GatewayEvent, ProtocolWireEvent, ProviderEvent, ResponseMeta,
};
use gateway_core::metering::{CalculatedCost, ProviderReportedCost, Usage};
use gateway_core::upstream::UpstreamSendState;
use gateway_protocol::openai::OPENAI_PROTOCOL;
use gateway_protocol::openai::events::{TokenUsage, billable_usage_is_complete, extract_usage};
use gateway_protocol::openai::sse::{SseEventDecoder, SseFrame};
use serde_json::Value;

use super::GrokInferenceTransportErrorKind;
use super::request::GrokResponsesRequest;
use super::upstream_error::{classify_grok_quota_failure, scrub_account_fingerprints};
use crate::billing::grok_billing_breakdown_with_override;

/// 单次官方 Grok Responses 尝试的增量解码器
///
/// 每个上游 event 同时保留 OpenAI wire，并在可识别时附加 canonical facts
pub struct GrokResponseDecoder {
    pricing: Option<gateway_core::metering::ModelPriceOverride>,
    decoder: SseEventDecoder,
    upstream_model: String,
    response_id: Option<String>,
    completed: bool,
    has_tool_call: bool,
    response_service_tier: Option<String>,
    requires_provider_cost: bool,
    api_key: Option<crate::SecretValue>,
}

impl GrokResponseDecoder {
    /// 使用路由后最终发往上游的请求模型计价，并在响应缺少模型时用于 canonical 兜底
    pub fn new(upstream_model: impl Into<String>) -> Self {
        Self {
            decoder: SseEventDecoder::default(),
            pricing: None,
            upstream_model: upstream_model.into(),
            response_id: None,
            completed: false,
            has_tool_call: false,
            response_service_tier: None,
            requires_provider_cost: false,
            api_key: None,
        }
    }

    #[must_use]
    pub fn with_pricing(
        mut self,
        pricing: Option<gateway_core::metering::ModelPriceOverride>,
    ) -> Self {
        self.pricing = pricing;
        self
    }

    /// 使用最终请求中的原生工具声明判断是否需要上游费用事实
    #[must_use]
    pub fn for_request(upstream_model: impl Into<String>, request: &GrokResponsesRequest) -> Self {
        Self {
            requires_provider_cost: request.body().get("tool_choice").and_then(Value::as_str)
                != Some("none")
                && request
                    .body()
                    .get("tools")
                    .and_then(Value::as_array)
                    .is_some_and(|tools| {
                        tools.iter().any(|tool| {
                            !matches!(
                                tool.get("type").and_then(Value::as_str),
                                Some("function" | "custom" | "mcp")
                            )
                        })
                    }),
            ..Self::new(upstream_model)
        }
    }

    pub(crate) fn with_api_key(mut self, key: Option<crate::SecretValue>) -> Self {
        self.api_key = key;
        self
    }

    /// 上游报告的实际服务档位，供费用与持久观测共用
    #[must_use]
    pub fn response_service_tier(&self) -> Option<&str> {
        self.response_service_tier.as_deref()
    }

    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<ProviderEvent>, ProviderError> {
        let frames = self.decoder.push_frames(chunk);
        self.decode(frames)
    }

    pub fn finish(&mut self) -> Result<Vec<ProviderEvent>, ProviderError> {
        let frames = self.decoder.finish_frames();
        let events = self.decode(frames)?;
        if !self.completed {
            return Err(protocol_error_marker());
        }
        Ok(events)
    }

    fn decode(&mut self, frames: Vec<SseFrame>) -> Result<Vec<ProviderEvent>, ProviderError> {
        let mut output = Vec::new();
        if self.completed {
            return Ok(output);
        }
        for frame in frames {
            let (raw, events) = frame.into_parts();
            let raw = bytes::Bytes::from(raw);
            if events.is_empty() {
                output.push(ProviderEvent::wire(
                    ProtocolWireEvent::raw_sse(OPENAI_PROTOCOL, raw).map_err(protocol_error)?,
                ));
                continue;
            }
            for (index, event) in events.into_iter().enumerate() {
                let Ok(value) = serde_json::from_str::<Value>(&event.data) else {
                    if index == 0 {
                        output.push(ProviderEvent::wire(
                            ProtocolWireEvent::raw_sse(OPENAI_PROTOCOL, raw.clone())
                                .map_err(protocol_error)?,
                        ));
                    }
                    continue;
                };
                let event_type = value
                    .get("type")
                    .and_then(Value::as_str)
                    .or(event.event.as_deref())
                    .unwrap_or_default()
                    .to_owned();
                if let Some(response) = value.get("response") {
                    if let Some(tier) = response.get("service_tier").and_then(Value::as_str) {
                        self.response_service_tier = Some(tier.trim().to_owned());
                    }
                    self.requires_provider_cost |= !token_only_response(response);
                    self.has_tool_call |= response
                        .get("output")
                        .and_then(Value::as_array)
                        .is_some_and(|items| items.iter().any(client_tool_call));
                }
                if let Some(item) = value.get("item") {
                    self.requires_provider_cost |= !token_only_output(item);
                    self.has_tool_call |= client_tool_call(item);
                }
                let mut facts = Vec::new();
                // 终态校验生命周期与计量；正文事件仅保留原生 wire，不构造中间内容状态
                let terminal = matches!(
                    event_type.as_str(),
                    "response.completed" | "response.incomplete"
                );
                match self.decode_event(&event_type, &value, &mut facts) {
                    Ok(()) => {}
                    Err(error) if !terminal && error.kind() == ProviderErrorKind::Protocol => {
                        facts.clear()
                    }
                    Err(error) => return Err(error),
                }
                let wire = if index == 0 {
                    ProtocolWireEvent::json_with_raw_sse_metadata(
                        OPENAI_PROTOCOL,
                        event.event,
                        value,
                        raw.clone(),
                        event.id,
                        event.retry,
                    )
                } else {
                    ProtocolWireEvent::json_with_sse_metadata(
                        OPENAI_PROTOCOL,
                        event.event,
                        value,
                        event.id,
                        event.retry,
                    )
                }
                .map_err(protocol_error)?;
                output.push(if facts.is_empty() {
                    ProviderEvent::wire(wire)
                } else {
                    ProviderEvent::canonical_with_wire(facts, wire)
                });
                // Provider 在终态后结束流，同一 chunk 的尾帧也不能再越过执行边界
                if self.completed {
                    return Ok(output);
                }
            }
        }
        Ok(output)
    }

    fn decode_event(
        &mut self,
        event_type: &str,
        value: &Value,
        output: &mut Vec<GatewayEvent>,
    ) -> Result<(), ProviderError> {
        if self.completed {
            return Err(protocol_error_marker());
        }

        match event_type {
            "response.created" | "response.in_progress" => self.start(value, output),
            "response.completed" | "response.incomplete" => {
                self.complete(event_type, value, output)
            }
            "response.failed" | "error" => {
                let sanitized = self.api_key.as_ref().and_then(|key| {
                    serde_json::from_slice::<Value>(&super::upstream_error::redact_key(
                        value.to_string().as_bytes(),
                        key.expose(),
                    ))
                    .ok()
                });
                Err(upstream_event_error(sanitized.as_ref().unwrap_or(value)))
            }
            _ => Ok(()),
        }
    }

    fn start(
        &mut self,
        value: &Value,
        output: &mut Vec<GatewayEvent>,
    ) -> Result<(), ProviderError> {
        if self.response_id.is_some() {
            return self.confirm_response_id(value);
        }
        let response = response_object(value).ok_or_else(protocol_error_marker)?;
        let response_id = required_text(response, "id")?;
        let model = response
            .get("model")
            .and_then(Value::as_str)
            .filter(|model| !model.is_empty())
            .unwrap_or(&self.upstream_model)
            .to_owned();
        self.response_id = Some(response_id.clone());
        output.push(GatewayEvent::Started(ResponseMeta::new(response_id, model)));
        Ok(())
    }

    fn confirm_response_id(&self, value: &Value) -> Result<(), ProviderError> {
        let response = response_object(value).ok_or_else(protocol_error_marker)?;
        let response_id = required_text(response, "id")?;
        if self.response_id.as_deref() == Some(response_id.as_str()) {
            Ok(())
        } else {
            Err(protocol_error_marker())
        }
    }

    fn complete(
        &mut self,
        event_type: &str,
        value: &Value,
        output: &mut Vec<GatewayEvent>,
    ) -> Result<(), ProviderError> {
        let response = response_object(value).ok_or_else(protocol_error_marker)?;
        let response_id = required_text(response, "id")?;
        if self.response_id.as_deref() != Some(response_id.as_str()) {
            return Err(protocol_error_marker());
        }
        let usage = extract_usage(response);
        if let Some(usage) = usage {
            output.push(GatewayEvent::Usage(core_usage(usage)));
        }
        let model = response
            .get("model")
            .and_then(Value::as_str)
            .filter(|model| !model.is_empty())
            .unwrap_or(&self.upstream_model)
            .to_owned();
        if let Some(cost) = provider_reported_cost(response)? {
            output.push(GatewayEvent::ProviderCost(cost));
        } else if !self.requires_provider_cost
            && let Some(cost) = usage.and_then(|usage| {
                // 已报告金额仍优先；本地估价只使用实际发送模型，响应模型仅作观测
                calculated_cost(
                    response,
                    &self.upstream_model,
                    usage,
                    self.response_service_tier(),
                    self.pricing.as_ref(),
                )
            })
        {
            output.push(GatewayEvent::CalculatedCost(cost));
        }
        let incomplete = event_type == "response.incomplete"
            || response.get("status").and_then(Value::as_str) == Some("incomplete");
        let finish_reason = if incomplete {
            incomplete_finish_reason(response)
        } else if self.has_tool_call {
            FinishReason::ToolCall
        } else {
            FinishReason::Stop
        };
        output.push(GatewayEvent::Completed(
            ResponseMeta::new(response_id, model).with_finish_reason(finish_reason),
        ));
        self.completed = true;
        Ok(())
    }
}

fn response_object(value: &Value) -> Option<&Value> {
    value
        .get("response")
        .filter(|response| response.is_object())
}

fn required_text(value: &Value, field: &str) -> Result<String, ProviderError> {
    value
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
        .ok_or_else(protocol_error_marker)
}

fn client_tool_call(item: &Value) -> bool {
    matches!(
        item.get("type").and_then(Value::as_str),
        Some("function_call" | "custom_tool_call")
    )
}

fn core_usage(usage: TokenUsage) -> Usage {
    let mut normalized = Usage::new();
    normalized.input_tokens = Some(usage.input_tokens);
    normalized.output_tokens = Some(usage.output_tokens);
    normalized.cached_input_tokens = Some(usage.cached_input_tokens);
    normalized.cache_write_input_tokens = Some(usage.cache_write_input_tokens);
    normalized.reasoning_output_tokens = Some(usage.reasoning_output_tokens);
    normalized.image_input_tokens = Some(usage.image_input_tokens);
    normalized.image_output_tokens = Some(usage.image_output_tokens);
    normalized.total_tokens = Some(usage.total_tokens);
    normalized
}

fn provider_reported_cost(response: &Value) -> Result<Option<ProviderReportedCost>, ProviderError> {
    let Some(value) = response.pointer("/usage/cost_in_usd_ticks") else {
        return Ok(None);
    };
    let ticks = value.as_u64().ok_or_else(protocol_error_marker)?;
    // 官方 Grok REST 层会把未报告费用回填为 0，只有正数才是已报告账单
    if ticks == 0 {
        return Ok(None);
    }
    ProviderReportedCost::from_usd_ticks(u128::from(ticks))
        .map(Some)
        .map_err(protocol_error)
}

// cost_in_usd_ticks 已包含服务端工具费；缺少该字段时，只有全部按 token
// 计费的响应才能确定总价
fn token_only_output(item: &Value) -> bool {
    matches!(
        item.get("type").and_then(Value::as_str),
        Some(
            "message"
                | "reasoning"
                | "function_call"
                | "custom_tool_call"
                | "mcp_call"
                | "mcp_list_tools"
                | "mcp_approval_request"
                | "compaction"
        )
    )
}

fn token_only_response(response: &Value) -> bool {
    let empty = |value: &Value| value.as_object().is_some_and(serde_json::Map::is_empty);
    response.get("tool_usage").is_none_or(empty)
        && response
            .pointer("/usage/server_side_tool_usage")
            .is_none_or(empty)
        && response
            .pointer("/usage/num_server_side_tool_calls")
            .is_none_or(|value| value.as_u64() == Some(0))
        && response.get("output").is_none_or(|value| {
            value
                .as_array()
                .is_some_and(|items| items.iter().all(token_only_output))
        })
}

fn calculated_cost(
    response: &Value,
    model: &str,
    usage: TokenUsage,
    service_tier: Option<&str>,
    pricing: Option<&gateway_core::metering::ModelPriceOverride>,
) -> Option<CalculatedCost> {
    if !billable_usage_is_complete(response, usage)
        || usage.image_input_tokens > 0
        || usage.image_output_tokens > 0
    {
        return None;
    }
    let breakdown = grok_billing_breakdown_with_override(
        model,
        usage.input_tokens,
        usage.output_tokens,
        usage.cached_input_tokens,
        usage.cache_write_input_tokens,
        service_tier,
        pricing,
    )?;
    Some(breakdown.calculated_cost())
}

fn incomplete_finish_reason(response: &Value) -> FinishReason {
    match response
        .pointer("/incomplete_details/reason")
        .and_then(Value::as_str)
    {
        Some("max_output_tokens" | "max_tokens" | "max_prompt_tokens" | "max_time_limit") => {
            FinishReason::Length
        }
        Some("content_filter") => FinishReason::ContentFilter,
        _ => FinishReason::Other,
    }
}

fn upstream_event_error(value: &Value) -> ProviderError {
    let code = upstream_error_field(value, "code");
    // 顶层 type 是 SSE 事件名，只有错误对象内的 type 才属于上游错误事实
    let error_type = value
        .pointer("/error/type")
        .or_else(|| value.pointer("/response/error/type"))
        .and_then(Value::as_str);
    let message = upstream_error_field(value, "message");
    let kind = if let Some(quota) = classify_grok_quota_failure(code, error_type, message) {
        GrokInferenceTransportErrorKind::from_quota(quota)
    } else {
        match code {
            Some("invalid_request" | "invalid_prompt") => {
                GrokInferenceTransportErrorKind::InvalidRequest
            }
            Some("unsupported" | "unsupported_feature") => {
                GrokInferenceTransportErrorKind::Unsupported
            }
            Some("unauthorized" | "invalid_token" | "invalid_api_key") => {
                GrokInferenceTransportErrorKind::Unauthorized
            }
            Some("permission_denied") => GrokInferenceTransportErrorKind::PermissionDenied,
            Some("rate_limit_exceeded") => GrokInferenceTransportErrorKind::RateLimited,
            _ => GrokInferenceTransportErrorKind::Unavailable,
        }
    };
    let mut error = ProviderError::new(kind.provider_kind(), UpstreamSendState::Sent)
        .with_diagnostic(ProviderDiagnostic::new(kind.diagnostic_message()))
        .with_raw_upstream_error(gateway_core::error::RawUpstreamError::new(
            value.to_string(),
        ))
        .with_upstream_failure_fields(gateway_core::upstream::UpstreamFailureFields {
            status: value
                .get("status")
                .or_else(|| value.get("status_code"))
                .or_else(|| value.pointer("/error/status"))
                .or_else(|| value.pointer("/response/error/status"))
                .and_then(Value::as_u64)
                .and_then(|value| u16::try_from(value).ok())
                .filter(|value| (400..=599).contains(value)),
            code: code.map(str::to_owned),
            error_type: error_type.map(str::to_owned),
            message: message.map(str::to_owned),
        });
    if let Some(code) = code {
        error = error.with_upstream_code(OpaqueUpstreamValue::new(code.to_owned()));
    }
    // 结构化 message/code/type 供原客户端展示与重试分类；message 先脱去
    // 账号指纹（上游限流文案内嵌 team UUID），非结构化正文不透出
    if let Some(message) = message {
        error = error.with_client_visible_upstream_error(ClientVisibleUpstreamError::new(
            scrub_account_fingerprints(message),
            code.map(str::to_owned),
            error_type.map(str::to_owned),
        ));
    }
    error
}

fn upstream_error_field<'a>(value: &'a Value, field: &str) -> Option<&'a str> {
    value
        .pointer(&format!("/error/{field}"))
        .or_else(|| value.pointer(&format!("/response/error/{field}")))
        .or_else(|| value.get(field))
        .and_then(Value::as_str)
}

fn protocol_error(error: impl std::error::Error + Send + Sync + 'static) -> ProviderError {
    protocol_error_marker().with_source(error)
}

fn protocol_error_marker() -> ProviderError {
    ProviderError::new(ProviderErrorKind::Protocol, UpstreamSendState::Sent)
        .redact_sensitive_context("invalid upstream event")
}
