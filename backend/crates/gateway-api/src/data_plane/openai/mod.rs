//! 绑定 OpenAI Provider 的 Images、独立搜索、视频、听写、Live 与 Skydive 客户端入口

mod endpoints;
mod images;
mod live;
mod search;
mod skydive;
mod transcription;
mod video;

use axum::{Router, http::HeaderMap, routing::post};
use gateway_core::{
    engine::execution::AuthenticatedClient,
    error::{GatewayError, GatewayErrorKind},
    routing::ProviderKind,
};

use super::{
    auth::{ClientAccessError, authenticate_provider_client},
    service::DataPlaneService,
};

pub(super) const PROVIDER: &str = "openai";

pub(super) fn provider_kind() -> Result<ProviderKind, GatewayError> {
    ProviderKind::new(PROVIDER).map_err(|_| {
        GatewayError::new(
            GatewayErrorKind::Internal,
            "OpenAI provider identifier is invalid.",
        )
    })
}

async fn authenticate_openai_client(
    service: &DataPlaneService,
    headers: &HeaderMap,
) -> Result<AuthenticatedClient, ClientAccessError> {
    authenticate_provider_client(service, headers, PROVIDER).await
}

pub(crate) const IMAGE_GENERATIONS_PATH: &str = "/v1/images/generations";
pub(crate) const IMAGE_EDITS_PATH: &str = "/v1/images/edits";
const TRANSCRIPTIONS_PATH: &str = "/v1/audio/transcriptions";
pub(crate) const SEARCH_PATH: &str = "/v1/alpha/search";

pub(crate) fn router() -> Router<crate::ApiState> {
    Router::new()
        .route(IMAGE_GENERATIONS_PATH, post(images::image_generations))
        .route(IMAGE_EDITS_PATH, post(images::image_edits))
        .route(SEARCH_PATH, post(search::standalone_search))
        .route(TRANSCRIPTIONS_PATH, post(transcription::transcribe))
        .merge(live::router())
        .merge(skydive::router())
        .merge(video::router())
}
