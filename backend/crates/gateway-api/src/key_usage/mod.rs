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

#[cfg(feature = "openapi")]
pub(crate) fn openapi() -> utoipa::openapi::OpenApi {
    #[derive(utoipa::OpenApi)]
    #[openapi(
        components(schemas(crate::admin::observability::UsageRecordKind)),
        paths(version, config, overview, records)
    )]
    struct Api;

    <Api as utoipa::OpenApi>::openapi()
}

pub(crate) fn router<S>() -> Router<S>
where
    S: SessionState + Clone + Send + Sync + 'static,
{
    Router::new()
        .route(VERSION_PATH, get(version::<S>))
        .route(CONFIG_PATH, get(config::<S>))
        .route(OVERVIEW_PATH, get(overview::<S>))
        .route(RECORDS_PATH, get(records::<S>))
        .route("/api/key-usage", any(not_found))
        .route("/api/key-usage/{*path}", any(not_found))
        .method_not_allowed_fallback(method_not_allowed)
        .layer(middleware::map_response(crate::no_store))
}

const VERSION_PATH: &str = "/api/key-usage/version";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = VERSION_PATH, operation_id = "key_usage_version",
    security(("session" = [])),
    responses((status = 200, body = presenter::VersionView))
))]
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

const CONFIG_PATH: &str = "/api/key-usage/config";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = CONFIG_PATH, operation_id = "key_usage_config",
    security(("session" = [])),
    responses((status = 200, body = presenter::ConfigView))
))]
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

const OVERVIEW_PATH: &str = "/api/key-usage/overview";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = OVERVIEW_PATH, operation_id = "key_usage_overview", params(query::OverviewQuery),
    security(("session" = [])),
    responses((status = 200, body = presenter::OverviewView))
))]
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

const RECORDS_PATH: &str = "/api/key-usage/records";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = RECORDS_PATH, operation_id = "key_usage_records", params(query::RecordsQuery),
    security(("session" = [])),
    responses((status = 200, body = crate::admin::observability::PageData<presenter::RecordView>))
))]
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
