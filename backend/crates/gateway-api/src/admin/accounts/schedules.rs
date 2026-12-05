//! 管理端账号排班的读取与原子保存

use crate::SessionState;
use crate::admin::{
    AdminAuth, AdminEnvelope, AdminError, AdminJson, AdminResponse, wire::map_admin_service_error,
};
use axum::{Router, extract::State, http::StatusCode, response::IntoResponse, routing::post};
use gateway_admin::model::account_schedules::{ScheduleChange, ScheduleQuery};

pub fn router<S: SessionState + Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route("/api/admin/accounts/schedules/query", post(query::<S>))
        .route("/api/admin/accounts/schedules/update", post(save::<S>))
}

async fn query<S: SessionState + Send + Sync>(
    _auth: AdminAuth,
    State(state): State<S>,
    AdminJson(query): AdminJson<ScheduleQuery>,
) -> Result<impl IntoResponse, AdminError> {
    let page = state
        .admin_services()
        .account_schedules()
        .query(query)
        .await
        .map_err(map_admin_service_error)?;
    Ok(AdminResponse::new(StatusCode::OK, AdminEnvelope::ok(page)))
}

async fn save<S: SessionState + Send + Sync>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(change): AdminJson<ScheduleChange>,
) -> Result<impl IntoResponse, AdminError> {
    let revision = state
        .admin_services()
        .account_schedules()
        .save(change, &auth.context().mutation_context())
        .await
        .map_err(map_admin_service_error)?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        AdminEnvelope::ok(revision),
    ))
}
