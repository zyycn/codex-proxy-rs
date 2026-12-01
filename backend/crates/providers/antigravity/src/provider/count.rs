//! GenAI 原生计数与 Provider 计数端点的正文解包

use crate::transport::{sent, unsent};
use gateway_core::{
    engine::{AttemptContext, provider::NativeResponseTranslator},
    error::{ProviderError, ProviderErrorKind},
    event::ProtocolWireEvent,
    operation::Operation,
};
use gateway_protocol::genai::{GENAI_PROTOCOL, into_count_tokens_request};
use serde_json::{Map, Value};

pub(super) fn prepare(
    operation: Operation,
    context: &AttemptContext,
    api_model: Option<&str>,
) -> Result<(Operation, Option<Translator>), ProviderError> {
    let Operation::CountTokens(request) = &operation else {
        return Err(unsent(ProviderErrorKind::Unsupported));
    };
    let source = request.payload().protocol();
    if !matches!(source, GENAI_PROTOCOL | "token-count") {
        return Err(unsent(ProviderErrorKind::Unsupported));
    }
    let body: Map<String, Value> = serde_json::from_slice(request.payload().body())
        .map_err(|error| unsent(ProviderErrorKind::InvalidRequest).with_source(error))?;
    let body = match api_model {
        Some(model) => api_count_body(body, source, model, context)?,
        None => {
            let mut body = into_count_tokens_request(body)
                .map_err(|error| unsent(ProviderErrorKind::InvalidRequest).with_source(error))?;
            context.rewrite_count_prompt(GENAI_PROTOCOL, &mut body);
            body
        }
    };
    let bytes = serde_json::to_vec(&body).map_err(|_| unsent(ProviderErrorKind::InvalidRequest))?;
    let translated = source == "token-count";
    let operation = if translated {
        operation.translate_protocol_wire(GENAI_PROTOCOL, bytes.into())
    } else {
        let context = request.payload().context().clone();
        operation.replace_protocol_wire(Some(bytes.into()), context)
    }
    .map_err(|_| unsent(ProviderErrorKind::InvalidRequest))?;
    Ok((operation, translated.then_some(Translator)))
}

fn api_count_body(
    mut body: Map<String, Value>,
    source: &str,
    model: &str,
    context: &AttemptContext,
) -> Result<Map<String, Value>, ProviderError> {
    if source == "token-count" {
        let mut request = into_count_tokens_request(body)
            .map_err(|error| unsent(ProviderErrorKind::InvalidRequest).with_source(error))?;
        request.insert("model".into(), Value::String(format!("models/{model}")));
        context.rewrite_count_prompt(GENAI_PROTOCOL, &mut request);
        return Ok(Map::from_iter([(
            "generateContentRequest".into(),
            Value::Object(request),
        )]));
    }
    // 公开 GenAI 计数保留原生封套；内部模型必须与本轮实际选型一致
    let nested = ["generateContentRequest", "generate_content_request"]
        .into_iter()
        .find(|field| body.contains_key(*field));
    if let Some(field) = nested {
        let request = body
            .get_mut(field)
            .and_then(Value::as_object_mut)
            .ok_or_else(|| unsent(ProviderErrorKind::InvalidRequest))?;
        request.insert("model".into(), Value::String(format!("models/{model}")));
        context.rewrite_count_prompt(GENAI_PROTOCOL, request);
    } else {
        context.rewrite_count_prompt(GENAI_PROTOCOL, &mut body);
    }
    Ok(body)
}

pub(super) struct Translator;

impl NativeResponseTranslator for Translator {
    fn source_protocol(&self) -> &str {
        GENAI_PROTOCOL
    }
    fn target_protocol(&self) -> &str {
        "token-count"
    }
    fn translate(
        &mut self,
        event: &ProtocolWireEvent,
    ) -> Result<Vec<ProtocolWireEvent>, ProviderError> {
        let wire = match event.raw_json_body() {
            Some(raw) => ProtocolWireEvent::raw_json("token-count", raw.clone()),
            None => ProtocolWireEvent::json("token-count", None, event.data().clone()),
        };
        wire.map(|wire| vec![wire])
            .map_err(|_| sent(ProviderErrorKind::Protocol))
    }
}
