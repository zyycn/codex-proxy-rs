//! Images 原生响应按帧交付，只从完成事件和完整 JSON 提取用量

use gateway_core::metering::{CalculatedCost, PricingOverrides, Usage};
use gateway_protocol::openai::sse::{SseEventDecoder, SseFrame, sse_frame_is_done};

use super::*;
use crate::transport::CodexBackendSseStream;

// 不反序列化图片，避免为大段 base64 再分配一份字符串
#[derive(Deserialize)]
struct ImageEnvelope {
    #[serde(rename = "type")]
    kind: Option<String>,
    usage: Option<Value>,
    error: Option<serde::de::IgnoredAny>,
}

pub(super) fn json_metering(
    request: &[u8],
    body: &[u8],
    prices: &PricingOverrides,
) -> Option<(Usage, Option<CalculatedCost>)> {
    let raw = serde_json::from_slice::<ImageEnvelope>(body).ok()?.usage?;
    metering(request, &raw, prices)
}

pub(super) fn stream<'a>(
    mut body: CodexBackendSseStream,
    request: &'a [u8],
    context: &'a AttemptContext,
) -> impl futures::Stream<Item = Result<ProviderEvent, ProviderError>> + 'a {
    Box::pin(async_stream::try_stream! {
        let mut decoder = SseEventDecoder::default();
        let mut completed = false;
        loop {
            let next = tokio::select! {
                biased;
                _ = context.cancellation().cancelled() => Err(provider_error(ProviderErrorKind::Cancelled, UpstreamSendState::Sent)),
                _ = context.deadline().wait() => Err(provider_error(ProviderErrorKind::Timeout, UpstreamSendState::Sent)),
                chunk = body.next() => chunk.transpose().map_err(|error| map_stream_error(error, crate::config::CodexCapacityRetrySettings::default()).error.with_retry_prohibited()),
            }?;
            let frames = match &next {
                Some(bytes) => decoder.push_frames(bytes),
                None => decoder.finish_frames(),
            };
            for frame in frames {
                // Images 的完成事件可以直接由 EOF 收尾，兼容上游额外的 [DONE]
                let done = frame.events().is_empty() && std::str::from_utf8(frame.raw()).is_ok_and(sse_frame_is_done);
                if done && !completed {
                    Err(incomplete())?;
                }
                yield image_event(frame, request, context.pricing(), &mut completed)?;
                if done {
                    return;
                }
            }
            if next.is_none() {
                if !completed {
                    Err(incomplete())?;
                }
                return;
            }
        }
    })
}

fn incomplete() -> ProviderError {
    provider_error(ProviderErrorKind::Protocol, UpstreamSendState::Sent).with_retry_prohibited()
}

fn image_event(
    frame: SseFrame,
    request: &[u8],
    prices: &PricingOverrides,
    completed: &mut bool,
) -> Result<ProviderEvent, ProviderError> {
    let (raw, events) = frame.into_parts();
    let wire = ProtocolWireEvent::raw_sse(OPENAI_PROTOCOL, raw.into()).map_err(|_| incomplete())?;
    let mut event = ProviderEvent::wire(wire);
    for data in events {
        let envelope = serde_json::from_str::<ImageEnvelope>(&data.data).ok();
        let kind = envelope
            .as_ref()
            .and_then(|value| value.kind.as_deref())
            .or(data.event.as_deref());
        if matches!(kind, Some("error" | "image_generation.failed"))
            || envelope.as_ref().is_some_and(|value| value.error.is_some())
        {
            return Err(incomplete().with_atomic_client_events(vec![event]));
        }
        if kind == Some("image_generation.completed") {
            // 连接可能在带有 completed 事件名的图片正文中途断开
            let envelope = envelope.ok_or_else(incomplete)?;
            *completed = true;
            if let Some(raw) = envelope.usage
                && let Some((usage, cost)) = metering(request, &raw, prices)
            {
                event = event.with_fact(GatewayEvent::Usage(usage));
                if let Some(cost) = cost {
                    event = event.with_fact(GatewayEvent::CalculatedCost(cost));
                }
            }
        }
    }
    Ok(event)
}

fn metering(
    request_body: &[u8],
    raw: &Value,
    prices: &PricingOverrides,
) -> Option<(Usage, Option<CalculatedCost>)> {
    let mut usage = Usage::new();
    usage.input_tokens = raw.get("input_tokens").and_then(Value::as_u64);
    usage.output_tokens = raw.get("output_tokens").and_then(Value::as_u64);
    usage.cached_input_tokens = raw
        .pointer("/input_tokens_details/cached_tokens")
        .and_then(Value::as_u64);
    usage.image_input_tokens = raw
        .pointer("/input_tokens_details/image_tokens")
        .and_then(Value::as_u64);
    usage.image_output_tokens = raw
        .pointer("/output_tokens_details/image_tokens")
        .and_then(Value::as_u64);
    // 总量是上游独立报告的事实；图片明细是总输入/输出的子集，不能再次相加
    usage.total_tokens = raw.get("total_tokens").and_then(Value::as_u64);
    let cost = crate::billing::image_calculated_cost(request_body, raw, prices);
    (usage != Usage::default()).then_some((usage, cost))
}
