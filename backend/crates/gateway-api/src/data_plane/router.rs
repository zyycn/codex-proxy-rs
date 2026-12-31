//! 模型数据面路由

use axum::{
    Router,
    extract::DefaultBodyLimit,
    response::IntoResponse,
    routing::{get, post},
};

use super::{
    chat_completions::chat_completions,
    messages::{count_tokens, messages},
    models::{model_detail, models},
    responses::{responses, responses_websocket},
    usage,
};

use crate::ApiState;

// Core 使用操作类型，不根据这些协议路径分派业务
pub(super) use gateway_protocol::openai::RESPONSES_PATH;
pub(super) const MESSAGES_PATH: &str = "/v1/messages";
pub(super) const MESSAGE_TOKENS_PATH: &str = "/v1/messages/count_tokens";
pub(super) const CHAT_COMPLETIONS_PATH: &str = "/v1/chat/completions";
pub(super) const MODELS_PATH: &str = "/v1/models";
pub(super) const MODEL_DETAIL_PATH: &str = "/v1/models/{model_id}";
pub(super) const USAGE_PATH: &str = "/v1/usage";
pub(super) const PEER_LINK_PATH: &str = "/v1/cpr/link";

/// 构造模型数据面路由
pub(crate) fn router() -> Router<ApiState> {
    Router::new()
        .route(RESPONSES_PATH, get(responses_websocket).post(responses))
        .route(CHAT_COMPLETIONS_PATH, post(chat_completions))
        .route(MESSAGES_PATH, post(messages))
        .route(MESSAGE_TOKENS_PATH, post(count_tokens))
        .route(MODELS_PATH, get(models))
        // 官方 OpenAI 模型详情合同使用 path ID；它不属于 Admin API 约束
        .route(MODEL_DETAIL_PATH, get(model_detail))
        .merge(super::genai::router())
        .merge(usage::router())
        .merge(super::peer_link::router())
        .merge(super::openai::router())
        // 生成请求正文属于客户端/上游协议；代理不能用私有大小上限提前拒绝
        // 上游本可接受的未来 payload
        .layer(DefaultBodyLimit::disable())
        .merge(super::provider_endpoints::router())
}

/// 在读取正文前保存入口时刻，交给端点区分接收与执行耗时
#[derive(Clone, Copy)]
pub(crate) struct IngressStarted(pub(crate) std::time::Instant);

#[derive(Clone, Copy)]
pub(crate) enum DataPlaneNamespace {
    V1,
    GenAi,
}

impl DataPlaneNamespace {
    pub(crate) fn for_path(path: &str) -> Option<Self> {
        if path == "/v1" || path.starts_with("/v1/") {
            Some(Self::V1)
        } else if path == "/v1beta" || path.starts_with("/v1beta/") || path.starts_with("/v1beta:")
        {
            Some(Self::GenAi)
        } else {
            None
        }
    }

    pub(crate) const fn unmatched_path(self) -> &'static str {
        match self {
            Self::V1 => "/v1/<unmatched>",
            Self::GenAi => "/v1beta/<unmatched>",
        }
    }
}

/// 固定路由优先，仅在未命中时查找当前代次的动态端点
pub(crate) async fn fallback(
    axum::extract::State(service): axum::extract::State<super::service::DataPlaneService>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use crate::client_error::{ProtocolError, ProtocolErrorBody};
    let websocket = super::endpoints::is_websocket(&request);
    if service
        .execution()
        .has_endpoint(request.method().as_str(), request.uri().path(), websocket)
    {
        return super::endpoints::serve(&service, request, websocket)
            .await
            .into_response();
    }
    let Some(namespace) = DataPlaneNamespace::for_path(request.uri().path()) else {
        return next.run(request).await;
    };
    let response = super::error::protocol_error_response(
        axum::http::StatusCode::NOT_FOUND,
        ProtocolErrorBody {
            error: ProtocolError {
                kind: "invalid_request_error",
                code: "unknown_endpoint",
                message: "The requested API endpoint does not exist.".into(),
                param: None,
            },
        },
    );
    match namespace {
        DataPlaneNamespace::V1 => response,
        DataPlaneNamespace::GenAi => super::genai::project_error_response(response).await,
    }
}
