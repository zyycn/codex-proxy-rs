//! 管理端账号排班的读取与原子保存

use crate::SessionState;
use crate::admin::{AdminAuth, AdminError, AdminJson, AdminResponse};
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
        .await?;
    Ok(AdminResponse::new(StatusCode::OK, page))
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
        .await?;
    Ok(AdminResponse::new(StatusCode::OK, revision))
}
