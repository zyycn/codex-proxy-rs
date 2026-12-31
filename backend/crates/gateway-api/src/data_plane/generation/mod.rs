//! 生成与计数协议共用的解码事实和 HTTP 执行边界

pub(crate) mod http;
mod keepalive;
mod request;
mod response;
mod validation;

pub(crate) use http::{GenerationHttpRequest, ResponseAuthorization, execute_prepared_generation};
pub use request::{ContinuationIntent, DecodedGenerationRequest, GenerationRequestMetadata};

use axum::http::HeaderMap;
use gateway_core::operation::OperationKind;
use gateway_protocol::anthropic::ANTHROPIC_PROTOCOL;
use gateway_protocol::openai::OPENAI_PROTOCOL;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GenerationEndpoint {
    Chat,
    Responses,
    Messages,
    MessageTokenCount,
    GenAi,
    GenAiTokenCount,
}

impl GenerationEndpoint {
    pub(crate) fn input(self, request: DecodedGenerationRequest) -> GenerationInput {
        GenerationInput {
            endpoint: self,
            model: request.metadata.requested_model.clone(),
            stream: request.metadata.stream,
            decoded: Some(request),
        }
    }

    pub(crate) const fn wire(self) -> &'static str {
        match self {
            Self::Chat => gateway_protocol::chat_completions::CHAT_PROTOCOL,
            Self::Responses => OPENAI_PROTOCOL,
            Self::GenAi | Self::GenAiTokenCount => gateway_protocol::genai::GENAI_PROTOCOL,
            Self::Messages | Self::MessageTokenCount => ANTHROPIC_PROTOCOL,
        }
    }

    pub(crate) const fn path(self) -> &'static str {
        match self {
            Self::Chat => super::router::CHAT_COMPLETIONS_PATH,
            Self::Responses => super::router::RESPONSES_PATH,
            Self::GenAi | Self::GenAiTokenCount => super::genai::MODEL_ACTION_PATH,
            Self::Messages => super::router::MESSAGES_PATH,
            Self::MessageTokenCount => super::router::MESSAGE_TOKENS_PATH,
        }
    }

    pub(crate) const fn operation(self) -> OperationKind {
        match self {
            Self::Chat | Self::Responses | Self::Messages | Self::GenAi => OperationKind::Generate,
            Self::MessageTokenCount | Self::GenAiTokenCount => OperationKind::CountTokens,
        }
    }
}

pub(crate) struct GenerationInput {
    pub(super) endpoint: GenerationEndpoint,
    pub(super) model: String,
    pub(super) stream: bool,
    // GenAI 从 URL 取路由事实，直到 terminal 才首次解码正文
    pub(super) decoded: Option<DecodedGenerationRequest>,
}

impl GenerationInput {
    fn decode(
        &self,
        body: &axum::body::Bytes,
        headers: &HeaderMap,
        maximum: usize,
    ) -> Result<DecodedGenerationRequest, gateway_core::engine::middleware::MiddlewareError> {
        use gateway_core::engine::middleware::MiddlewareError;
        match self.endpoint {
            GenerationEndpoint::Chat => {
                super::body::decompress_request_bytes(body.clone(), headers, maximum)
                    .and_then(|body| super::chat_completions::decode_request(&body, headers))
                    .map_err(|error| {
                        MiddlewareError::Gateway(
                            gateway_core::error::GatewayError::new(
                                gateway_core::error::GatewayErrorKind::InvalidRequest,
                                "The Chat request is invalid.",
                            )
                            .with_source(error),
                        )
                    })
            }
            GenerationEndpoint::GenAi | GenerationEndpoint::GenAiTokenCount => {
                super::genai::decode(
                    &self.model,
                    self.stream,
                    self.endpoint,
                    body.clone(),
                    headers,
                )
                .map_err(MiddlewareError::Gateway)
            }
            GenerationEndpoint::Responses => {
                super::responses::decode_request_with_headers(body, headers, maximum)
                    .map_err(|_| MiddlewareError::Rejected)
            }
            GenerationEndpoint::Messages | GenerationEndpoint::MessageTokenCount => {
                let body = super::body::decompress_request_bytes(body.clone(), headers, maximum)
                    .map_err(|_| MiddlewareError::Rejected)?;
                super::messages::decode_request(&body, headers, self.endpoint)
                    .map_err(|_| MiddlewareError::Rejected)
            }
        }
    }
}
