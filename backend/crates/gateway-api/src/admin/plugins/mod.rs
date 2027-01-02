//! 插件管理 HTTP 路由的组合入口与共用请求类型

use gateway_admin::model::problem::CommonError;
mod artifacts;
mod catalog;
mod distribution;
mod instances;
mod management;

pub(super) use management::{model_router, public_router};

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct IdRequest {
    id: String,
}

pub(super) fn router<S: crate::SessionState + Clone + Send + Sync + 'static>() -> axum::Router<S> {
    artifacts::router()
        .merge(catalog::router())
        .merge(distribution::router())
        .merge(instances::router())
        .merge(management::router())
}

fn body_error(error: axum::extract::rejection::BytesRejection) -> super::AdminError {
    if error.status() == axum::http::StatusCode::PAYLOAD_TOO_LARGE {
        CommonError::PayloadTooLarge.into()
    } else {
        CommonError::InvalidBody.into()
    }
}
