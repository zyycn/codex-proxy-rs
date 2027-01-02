//! 固定 `/api/admin` 观测路由与 handler

use crate::SessionState;

use super::*;

pub fn router<S>() -> Router<S>
where
    S: SessionState + Clone + Send + Sync + 'static,
{
    Router::new()
        .route(queues::PATH, axum::routing::post(super::queues::read::<S>))
        .route(DASHBOARD_SUMMARY_PATH, get(dashboard_summary::<S>))
        .route(DASHBOARD_TREND_PATH, get(dashboard_trend::<S>))
        .route(USAGE_RECORDS_PATH, get(usage_records::<S>))
        .route(USAGE_RECORD_DETAIL_PATH, get(usage_record_detail::<S>))
        .route(USAGE_RECORDS_SUMMARY_PATH, get(usage_records_summary::<S>))
        .route(
            USAGE_INSIGHTS_OVERVIEW_PATH,
            get(usage_insights_overview::<S>),
        )
        .route(USAGE_HEALTH_PATH, get(usage_health::<S>))
        .route(USAGE_PERFORMANCE_PATH, get(usage_performance::<S>))
        .route(USAGE_COST_PATH, get(usage_cost::<S>))
        .route(
            USAGE_INSIGHTS_DIAGNOSTICS_PATH,
            get(usage_insights_diagnostics::<S>),
        )
        .route(OPS_ERRORS_PATH, get(ops_errors::<S>))
        .route(export::PATH, get(super::export::download::<S>))
}

const DASHBOARD_SUMMARY_PATH: &str = "/api/admin/dashboard/summary";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = DASHBOARD_SUMMARY_PATH, params(DashboardQuery),
    responses((status = 200, body = DashboardDataView))
))]
pub(crate) async fn dashboard_summary<S>(
    _auth: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<DashboardQuery>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let kind = query.trend_kind()?;
    // 概览与独立趋势使用同一部署日界
    let range = dashboard_today_range(
        query.start_time.as_deref(),
        query.end_time.as_deref(),
        query.period.as_deref(),
        query.as_of,
        state.admin_services().timezone(),
    )?;
    let result = state
        .admin_services()
        .observability()
        .dashboard_summary(range, domain_trend_kind(kind))
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        dashboard_view(result, kind, time),
    ))
}

const DASHBOARD_TREND_PATH: &str = "/api/admin/dashboard/trend";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = DASHBOARD_TREND_PATH, params(DashboardQuery),
    responses((status = 200, body = TrendData))
))]
pub(crate) async fn dashboard_trend<S>(
    _auth: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<DashboardQuery>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let kind = query.trend_kind()?;
    let range = dashboard_today_range(
        query.start_time.as_deref(),
        query.end_time.as_deref(),
        query.period.as_deref(),
        query.as_of,
        state.admin_services().timezone(),
    )?;
    let result = state
        .admin_services()
        .observability()
        .dashboard_trend(range, domain_trend_kind(kind))
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        trend_view(result, kind, time),
    ))
}

const USAGE_RECORDS_PATH: &str = "/api/admin/usage/records";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = USAGE_RECORDS_PATH, params(UsageQuery),
    responses((status = 200, body = PageData<UsageListRecordView>))
))]
pub(crate) async fn usage_records<S>(
    _auth: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<UsageQuery>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let command = usage_command(&query, state.admin_services().timezone())?;
    let result = state
        .admin_services()
        .observability()
        .usage_records(command)
        .await?;
    let data = usage_page_view(result, time);
    Ok(AdminResponse::new(StatusCode::OK, data))
}

const USAGE_RECORD_DETAIL_PATH: &str = "/api/admin/usage/records/detail";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = USAGE_RECORD_DETAIL_PATH, params(DetailQuery),
    responses((status = 200, body = UsageRecordDetailView))
))]
pub(crate) async fn usage_record_detail<S>(
    _auth: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<DetailQuery>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    query.validate()?;
    let result = state
        .admin_services()
        .observability()
        .usage_record_detail(query.id.trim())
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        usage_detail_view(result, time),
    ))
}

const USAGE_RECORDS_SUMMARY_PATH: &str = "/api/admin/usage/records/summary";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = USAGE_RECORDS_SUMMARY_PATH, params(UsageAnalyticsQuery),
    responses((status = 200, body = UsageSummaryView))
))]
pub(crate) async fn usage_records_summary<S>(
    _auth: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<UsageAnalyticsQuery>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let range = usage_range(
        query.start_time.as_deref(),
        query.end_time.as_deref(),
        query.period.as_deref(),
        query.as_of,
        state.admin_services().timezone(),
    )?;
    let filter = domain::UsageFilter {
        provider_kind: non_empty(query.provider),
        ..Default::default()
    };
    let result = state
        .admin_services()
        .observability()
        .usage_summary(range, filter)
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        usage_summary_view(
            result,
            crate::time::TimePresenter::new(state.admin_services().timezone()),
        ),
    ))
}

const USAGE_INSIGHTS_OVERVIEW_PATH: &str = "/api/admin/usage/insights/overview";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = USAGE_INSIGHTS_OVERVIEW_PATH, params(UsageAnalyticsQuery),
    responses((status = 200, body = UsageInsightsOverviewView))
))]
pub(crate) async fn usage_insights_overview<S>(
    _auth: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<UsageAnalyticsQuery>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let range = usage_range(
        query.start_time.as_deref(),
        query.end_time.as_deref(),
        query.period.as_deref(),
        query.as_of,
        state.admin_services().timezone(),
    )?;
    let filter = domain::UsageFilter {
        provider_kind: non_empty(query.provider),
        ..Default::default()
    };
    let result = state
        .admin_services()
        .observability()
        .usage_insights(range, filter)
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        usage_insights_view(result, time),
    ))
}

const USAGE_HEALTH_PATH: &str = "/api/admin/usage/insights/health";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = USAGE_HEALTH_PATH, params(UsageAnalyticsQuery),
    responses((status = 200, body = UsageMetricView))
))]
pub(crate) async fn usage_health<S>(
    _auth: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<UsageAnalyticsQuery>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    usage_metric_response(state, query, domain::UsageInsightMetric::Health).await
}

const USAGE_PERFORMANCE_PATH: &str = "/api/admin/usage/insights/performance";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = USAGE_PERFORMANCE_PATH,
    params(UsageAnalyticsQuery, ("metric" = UsagePerformanceMetricKind, Query)),
    responses((status = 200, body = UsageMetricView))
))]
pub(crate) async fn usage_performance<S>(
    _auth: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<UsageMetricQuery<UsagePerformanceMetricKind>>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let (range, metric) = query.into_parts();
    usage_metric_response(state, range, metric.into()).await
}

const USAGE_COST_PATH: &str = "/api/admin/usage/insights/cost";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = USAGE_COST_PATH,
    params(UsageAnalyticsQuery, ("metric" = UsageCostMetricKind, Query)),
    responses((status = 200, body = UsageMetricView))
))]
pub(crate) async fn usage_cost<S>(
    _auth: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<UsageMetricQuery<UsageCostMetricKind>>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let (range, metric) = query.into_parts();
    usage_metric_response(state, range, metric.into()).await
}

async fn usage_metric_response<S>(
    state: S,
    query: UsageAnalyticsQuery,
    metric: domain::UsageInsightMetric,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let range = usage_range(
        query.start_time.as_deref(),
        query.end_time.as_deref(),
        query.period.as_deref(),
        query.as_of,
        state.admin_services().timezone(),
    )?;
    let filter = domain::UsageFilter {
        provider_kind: non_empty(query.provider),
        ..Default::default()
    };
    let result = state
        .admin_services()
        .observability()
        .usage_metric(range, filter, metric)
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        usage_metric_view(result, time),
    ))
}

const USAGE_INSIGHTS_DIAGNOSTICS_PATH: &str = "/api/admin/usage/insights/diagnostics";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = USAGE_INSIGHTS_DIAGNOSTICS_PATH, params(DiagnosticsQuery),
    responses((status = 200, body = DiagnosticsView))
))]
pub(crate) async fn usage_insights_diagnostics<S>(
    _auth: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<DiagnosticsQuery>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let dimension = query.dimension()?;
    let range = usage_range(
        query.start_time.as_deref(),
        query.end_time.as_deref(),
        query.period.as_deref(),
        query.as_of,
        state.admin_services().timezone(),
    )?;
    let filter = domain::UsageFilter {
        provider_kind: non_empty(query.provider),
        model: non_empty(query.model),
        status_code: parse_status(query.status_code)?,
        ..domain::UsageFilter::default()
    };
    let result = state
        .admin_services()
        .observability()
        .diagnostics(range, filter, domain_diagnostic_dimension(dimension))
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        diagnostics_view(
            result,
            dimension,
            crate::time::TimePresenter::new(state.admin_services().timezone()),
        ),
    ))
}

const OPS_ERRORS_PATH: &str = "/api/admin/operations/errors";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = OPS_ERRORS_PATH, params(OpsQuery),
    responses((status = 200, body = PageData<OpsErrorView>))
))]
pub(crate) async fn ops_errors<S>(
    _auth: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<OpsQuery>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let command = ops_command(&query, state.admin_services().timezone())?;
    let result = state
        .admin_services()
        .observability()
        .ops_errors(command)
        .await?;
    let data = ops_page_view(result, time);
    Ok(AdminResponse::new(StatusCode::OK, data))
}
