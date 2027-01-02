//! 当前 Key 的单页用量 API；只暴露页面需要的只读字段

use axum::{
    Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    middleware,
    response::IntoResponse,
    routing::{any, get},
};
use gateway_admin::model::problem::{AuthError, CommonError};

use crate::{
    SessionState,
    admin::{AdminError, AdminQuery, AdminResponse},
    session,
};

mod presenter;
mod query;

pub(crate) fn router<S>() -> Router<S>
where
    S: SessionState + Clone + Send + Sync + 'static,
{
    Router::new()
        .route("/api/key-usage/version", get(version::<S>))
        .route("/api/key-usage/config", get(config::<S>))
        .route("/api/key-usage/overview", get(overview::<S>))
        .route("/api/key-usage/records", get(records::<S>))
        .route("/api/key-usage", any(not_found))
        .route("/api/key-usage/{*path}", any(not_found))
        .method_not_allowed_fallback(method_not_allowed)
        .layer(middleware::map_response(crate::no_store))
}

async fn version<S>(
    State(state): State<S>,
    headers: HeaderMap,
    AdminQuery(_): AdminQuery<query::EmptyQuery>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let version = state
        .admin_services()
        .key_usage()
        .version(session::value(&headers).as_deref())
        .await?
        .ok_or(AuthError::SessionRequired)?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        presenter::version(version),
    ))
}

async fn config<S>(
    State(state): State<S>,
    headers: HeaderMap,
    AdminQuery(_): AdminQuery<query::EmptyQuery>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let secret = state
        .admin_services()
        .key_usage()
        .config(session::value(&headers).as_deref())
        .await?
        .ok_or(AuthError::SessionRequired)?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        presenter::config(secret),
    ))
}

async fn overview<S>(
    State(state): State<S>,
    headers: HeaderMap,
    AdminQuery(query): AdminQuery<query::OverviewQuery>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let overview = state
        .admin_services()
        .key_usage()
        .overview(
            session::value(&headers).as_deref(),
            query.into_domain(state.admin_services().timezone())?,
        )
        .await?
        .ok_or(AuthError::SessionRequired)?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        presenter::overview(overview, time),
    ))
}

async fn records<S>(
    State(state): State<S>,
    headers: HeaderMap,
    AdminQuery(query): AdminQuery<query::RecordsQuery>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let records = state
        .admin_services()
        .key_usage()
        .records(
            session::value(&headers).as_deref(),
            query.into_domain(state.admin_services().timezone())?,
        )
        .await?
        .ok_or(AuthError::SessionRequired)?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        presenter::records(records, time),
    ))
}

async fn not_found() -> AdminError {
    CommonError::RouteNotFound.into()
}
async fn method_not_allowed() -> AdminError {
    CommonError::MethodNotAllowed.into()
}
