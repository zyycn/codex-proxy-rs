//! 单次响应直接映射为 Chat wire，原生观测与资源释放归现有执行链

use std::collections::HashMap;

use super::*;
use gateway_core::engine::provider::NativeResponseTranslator;
use gateway_protocol::{
    anthropic::ANTHROPIC_PROTOCOL,
    chat_completions::{CHAT_PROTOCOL, ChatError, is_assistant_role_chunk},
};
use serde_json::Map;

enum Encoder {
    Responses(responses::ChatStreamEncoder),
    Messages(messages::ChatStreamEncoder),
}

pub(super) struct ChatResponseTranslator {
    identity: ChatIdentity,
    request: Map<String, Value>,
    encoder: Encoder,
    complete_json: bool,
    streaming: bool,
    include_usage: bool,
    pub(super) tool_names: HashMap<String, String>,
}

impl ChatResponseTranslator {
    pub(super) fn new(
        target: ApiKeyProtocol,
        identity: ChatIdentity,
        request: &Map<String, Value>,
    ) -> Self {
        let include_usage = request.get("stream").and_then(Value::as_bool) != Some(true)
            || request
                .get("stream_options")
                .and_then(|value| value.get("include_usage"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
        let encoder = match target {
            ApiKeyProtocol::Responses => Encoder::Responses(responses::ChatStreamEncoder::new(
                identity.clone(),
                include_usage,
            )),
            ApiKeyProtocol::Messages => Encoder::Messages(
                messages::ChatStreamEncoder::with_request(identity.clone(), include_usage, request),
            ),
        };
        Self {
            identity,
            // 响应只需要工具声明，不为转换状态保留整份对话正文
            request: request
                .get("tools")
                .map(|tools| Map::from_iter([("tools".into(), tools.clone())]))
                .unwrap_or_default(),
            encoder,
            complete_json: false,
            streaming: request.get("stream").and_then(Value::as_bool) == Some(true),
            include_usage,
            tool_names: Default::default(),
        }
    }
}

impl NativeResponseTranslator for ChatResponseTranslator {
    fn source_protocol(&self) -> &str {
        match self.encoder {
            Encoder::Responses(_) => OPENAI_PROTOCOL,
            Encoder::Messages(_) => ANTHROPIC_PROTOCOL,
        }
    }

    fn target_protocol(&self) -> &str {
        CHAT_PROTOCOL
    }

    fn preserves_replayable_prelude(&self, translated: &ProtocolWireEvent) -> bool {
        self.streaming
            && matches!(self.encoder, Encoder::Responses(_))
            && is_assistant_role_chunk(translated.data())
    }

    fn translate(
        &mut self,
        event: &ProtocolWireEvent,
    ) -> Result<Vec<ProtocolWireEvent>, ProviderError> {
        if self.complete_json {
            return Err(response_error());
        }
        if let Some(raw) = event.raw_json_body() {
            let body = serde_json::from_slice(raw).map_err(|_| response_error())?;
            let mut response = match self.encoder {
                Encoder::Responses(_) => responses::project_response(&body, &self.identity),
                Encoder::Messages(_) => {
                    messages::project_response_with_request(&body, &self.identity, &self.request)
                }
            }
            .map_err(map_error)?;
            self.complete_json = true;
            if self.streaming {
                return wire_events(
                    gateway_protocol::chat_completions::completion_chunks(
                        &response,
                        self.include_usage,
                    )
                    .map_err(map_error)?,
                    &self.tool_names,
                );
            }
            restore_tool_names(&mut response, &self.tool_names);
            return ProtocolWireEvent::raw_json(
                CHAT_PROTOCOL,
                serde_json::to_vec(&response)
                    .map_err(|_| response_error())?
                    .into(),
            )
            .map(|wire| vec![wire])
            .map_err(|_| response_error());
        }
        if !event.has_json_data() {
            return Ok(Vec::new());
        }
        let chunks = match &mut self.encoder {
            Encoder::Responses(encoder) => encoder.push_event(event.event_type(), event.data()),
            Encoder::Messages(encoder) => encoder.push_event(event.event_type(), event.data()),
        }
        .map_err(map_error)?;
        wire_events(chunks, &self.tool_names)
    }

    fn finish(&mut self) -> Result<Vec<ProtocolWireEvent>, ProviderError> {
        if self.complete_json {
            return Ok(Vec::new());
        }
        let chunks = match &mut self.encoder {
            Encoder::Responses(encoder) => encoder.finish(),
            Encoder::Messages(encoder) => encoder.finish(),
        }
        .map_err(map_error)?;
        wire_events(chunks, &self.tool_names)
    }
}

fn wire_events(
    chunks: Vec<Value>,
    names: &HashMap<String, String>,
) -> Result<Vec<ProtocolWireEvent>, ProviderError> {
    chunks
        .into_iter()
        .map(|mut chunk| {
            restore_tool_names(&mut chunk, names);
            ProtocolWireEvent::json(CHAT_PROTOCOL, None, chunk).map_err(|_| response_error())
        })
        .collect()
}

fn restore_tool_names(response: &mut Value, names: &HashMap<String, String>) {
    if names.is_empty() {
        return;
    }
    let Some(choices) = response.get_mut("choices").and_then(Value::as_array_mut) else {
        return;
    };
    for choice in choices {
        for field in ["message", "delta"] {
            let Some(calls) = choice
                .get_mut(field)
                .and_then(|message| message.get_mut("tool_calls"))
                .and_then(Value::as_array_mut)
            else {
                continue;
            };
            for call in calls {
                for kind in ["function", "custom"] {
                    if let Some(name) = call.get_mut(kind).and_then(|tool| tool.get_mut("name"))
                        && let Some(original) = name.as_str().and_then(|name| names.get(name))
                    {
                        *name = original.clone().into();
                    }
                }
            }
        }
    }
}

fn map_error(error: ChatError) -> ProviderError {
    response_error().with_source(error)
}
