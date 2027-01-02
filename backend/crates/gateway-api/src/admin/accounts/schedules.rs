//! 管理端账号排班的读取与原子保存

use crate::SessionState;
use crate::admin::{AdminAuth, AdminError, AdminJson, AdminResponse};
use axum::{Router, extract::State, http::StatusCode, response::IntoResponse, routing::post};
#[cfg(feature = "openapi")]
use gateway_admin::model::account_schedules::ScheduleQueryResult;
use gateway_admin::model::account_schedules::{ScheduleChange, ScheduleQuery};

const QUERY_PATH: &str = "/api/admin/accounts/schedules/query";
const UPDATE_PATH: &str = "/api/admin/accounts/schedules/update";

#[cfg(feature = "openapi")]
pub(super) fn openapi() -> utoipa::openapi::OpenApi {
    #[derive(utoipa::OpenApi)]
    #[openapi(paths(query, save))]
    struct Api;
    <Api as utoipa::OpenApi>::openapi()
}

pub fn router<S: SessionState + Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route(QUERY_PATH, post(query::<S>))
        .route(UPDATE_PATH, post(save::<S>))
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = QUERY_PATH, operation_id = "query_account_schedules", request_body = ScheduleQuery,
    responses((status = 200, body = ScheduleQueryResult))
))]
async fn query<S: SessionState + Send + Sync>(
    _auth: AdminAuth,
    State(state): State<S>,
    AdminJson(query): AdminJson<ScheduleQuery>,
) -> Result<impl IntoResponse, AdminError> {
    let page = state
        .admin_services()
        .account_schedules()
        .query(query)
        .await?;
    Ok(AdminResponse::new(StatusCode::OK, page))
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = UPDATE_PATH, operation_id = "update_account_schedules", request_body = ScheduleChange,
    responses((status = 200, body = u64, content_type = "application/json"))
))]
async fn save<S: SessionState + Send + Sync>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(change): AdminJson<ScheduleChange>,
) -> Result<impl IntoResponse, AdminError> {
    let revision = state
        .admin_services()
        .account_schedules()
        .save(change, &auth.context().mutation_context())
        .await?;
    Ok(AdminResponse::new(StatusCode::OK, revision))
}
