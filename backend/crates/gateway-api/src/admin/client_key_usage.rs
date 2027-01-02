//! 管理员查看单个密钥的模型统计与手动对齐本期额度的接口

use axum::{Router, extract::State, http::StatusCode, response::IntoResponse, routing::get};
use chrono::{DateTime, Utc};
use gateway_admin::model::observability::{KeyStatisticsOverview, KeyUsageMetric, TimeRange};
use gateway_admin::model::problem::CommonError;
use gateway_admin::model::problem::InputError;
use gateway_admin::{
    AdminServices,
    model::client_keys::{
        ClientKeyBudgetMutationOrigin, ClientKeyBudgetReference, ClientKeyBudgetWindowPeriod,
        SetClientKeyBudgetWindow,
    },
};
use gateway_core::{account::ProviderAccountId, policy::ClientApiKeyId};
use serde::{Deserialize, Serialize};

use super::{
    AdminAuth, AdminError, AdminJson, AdminQuery, AdminResponse, client_keys::ClientBudgetView,
};
use crate::{SessionState, time::TimePresenter};

const LIST_KEY_BUDGET_REFERENCE_ACCOUNTS_PATH: &str =
    "/api/admin/client-keys/budget-reference-accounts";
const GET_KEY_STATISTICS_PATH: &str = "/api/admin/client-keys/statistics";
const GET_KEY_MODEL_TOTALS_PATH: &str = "/api/admin/client-keys/statistics/models";
const KEY_BUDGET_ALIGNMENT_PATH: &str = "/api/admin/client-keys/budget-alignment";
const STATISTICS_PERIODS: [&str; 2] = ["7d", "30d"];

pub(super) fn router<S: SessionState + Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route(LIST_KEY_BUDGET_REFERENCE_ACCOUNTS_PATH, get(accounts::<S>))
        .route(GET_KEY_STATISTICS_PATH, get(statistics::<S>))
        .route(GET_KEY_MODEL_TOTALS_PATH, get(models::<S>))
        .route(
            KEY_BUDGET_ALIGNMENT_PATH,
            get(preview::<S>).post(align::<S>),
        )
}

#[cfg(feature = "openapi")]
fn statistics_period_schema() -> utoipa::openapi::Object {
    use utoipa::openapi::{ObjectBuilder, Type};
    ObjectBuilder::new()
        .schema_type(Type::String)
        .enum_values(Some(STATISTICS_PERIODS))
        .build()
}

#[cfg_attr(feature = "openapi", derive(utoipa::IntoParams), into_params(parameter_in = Query))]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StatisticsQuery {
    id: String,
    #[cfg_attr(feature = "openapi", param(schema_with = statistics_period_schema))]
    period: Option<String>,
    #[serde(default)]
    metric: KeyUsageMetric,
    as_of: Option<i64>,
}

fn key_id(value: String) -> Result<ClientApiKeyId, AdminError> {
    ClientApiKeyId::new(value).map_err(|_| AdminError::invalid_field("id"))
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Serialize)]
struct KeyStatistics {
    budget: ClientBudgetView,
    dates: Vec<chrono::NaiveDate>,
    #[serde(rename = "asOf")]
    as_of: i64,
    #[serde(flatten)]
    overview: KeyStatisticsOverview,
}

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = GET_KEY_STATISTICS_PATH, operation_id = "get_key_statistics",
    params(StatisticsQuery),
    responses((status = 200, body = KeyStatistics))
))]
async fn statistics<S: SessionState>(
    _auth: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<StatisticsQuery>,
) -> Result<impl IntoResponse, AdminError> {
    let services = state.admin_services();
    let id = key_id(query.id.clone())?;
    let tz = services.timezone();
    let range = statistics_range(&query, tz)?;
    let budget = services.client_keys().budget(&id).await?;
    let overview = services
        .observability()
        .client_key_statistics(range, &id, query.metric)
        .await?;
    let end = tz.local(range.end).date_naive();
    let dates = tz
        .local(range.start)
        .date_naive()
        .iter_days()
        .take_while(|date| *date <= end)
        .collect();
    Ok(AdminResponse::new(
        StatusCode::OK,
        KeyStatistics {
            budget: ClientBudgetView::new(&budget, TimePresenter::new(tz)),
            dates,
            as_of: range.end.timestamp_millis(),
            overview,
        },
    ))
}

fn statistics_range(
    query: &StatisticsQuery,
    tz: gateway_core::time::DeploymentTimeZone,
) -> Result<TimeRange, AdminError> {
    let period = query.period.as_deref().unwrap_or("7d");
    if !STATISTICS_PERIODS.contains(&period) {
        return Err(InputError::StatisticsPeriodInvalid.into());
    }
    crate::time::query_range(
        None,
        None,
        Some(period),
        Some(query.as_of.unwrap_or_else(|| Utc::now().timestamp_millis())),
        tz,
        "7d",
    )
    .map_err(|_| CommonError::InvalidTimeRange.into())
}

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = GET_KEY_MODEL_TOTALS_PATH, operation_id = "get_key_model_totals",
    params(StatisticsQuery),
    responses((status = 200, body = Vec<gateway_admin::model::observability::KeyModelRow>))
))]
async fn models<S: SessionState>(
    _auth: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<StatisticsQuery>,
) -> Result<impl IntoResponse, AdminError> {
    let services = state.admin_services();
    let range = statistics_range(&query, services.timezone())?;
    let id = key_id(query.id)?;
    services.client_keys().budget(&id).await?;
    let items = services
        .observability()
        .client_key_models(range, &id)
        .await?;
    Ok(AdminResponse::new(StatusCode::OK, items))
}

#[cfg_attr(feature = "openapi", derive(utoipa::IntoParams), into_params(parameter_in = Query))]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AccountSearch {
    id: String,
    #[serde(default)]
    search: String,
    #[serde(default)]
    cursor: String,
}

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = LIST_KEY_BUDGET_REFERENCE_ACCOUNTS_PATH, operation_id = "list_key_budget_reference_accounts",
    params(AccountSearch),
    responses((status = 200, body = gateway_admin::model::client_keys::BudgetReferenceAccountPage))
))]
async fn accounts<S: SessionState>(
    _auth: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<AccountSearch>,
) -> Result<impl IntoResponse, AdminError> {
    let page = state
        .admin_services()
        .client_keys()
        .budget_reference_accounts(&key_id(query.id)?, &query.search, &query.cursor)
        .await?;
    Ok(AdminResponse::new(StatusCode::OK, page))
}

#[cfg_attr(feature = "openapi", derive(utoipa::IntoParams), into_params(parameter_in = Query))]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ReferenceQuery {
    id: String,
    account_id: String,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct KeyReferenceWindow {
    key: String,
    label: String,
    period: ClientKeyBudgetWindowPeriod,
    starts_at: DateTime<Utc>,
    ends_at: DateTime<Utc>,
    starts_at_display: String,
    ends_at_display: String,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Serialize)]
struct KeyAlignmentPreview {
    revision: u64,
    windows: Vec<KeyReferenceWindow>,
}

async fn reference_windows(
    services: &AdminServices,
    id: &ClientApiKeyId,
    account: String,
) -> Result<Vec<ClientKeyBudgetReference>, AdminError> {
    let account_id =
        ProviderAccountId::new(account).map_err(|_| AdminError::invalid_field("accountId"))?;
    let key = services.client_keys().get(id).await?;
    services
        .accounts()
        .key_budget_references(&account_id, &key.groups)
        .await
        .map_err(AdminError::from)
}

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = KEY_BUDGET_ALIGNMENT_PATH, operation_id = "preview_key_alignment",
    params(ReferenceQuery),
    responses((status = 200, body = KeyAlignmentPreview))
))]
async fn preview<S: SessionState>(
    _auth: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<ReferenceQuery>,
) -> Result<impl IntoResponse, AdminError> {
    let services = state.admin_services();
    let id = key_id(query.id)?;
    let time = TimePresenter::new(services.timezone());
    let windows = reference_windows(services, &id, query.account_id)
        .await?
        .into_iter()
        .map(
            |ClientKeyBudgetReference {
                 key,
                 label,
                 period,
                 bounds,
             }| KeyReferenceWindow {
                key,
                label,
                period,
                starts_at: bounds.starts_at,
                ends_at: bounds.ends_at,
                starts_at_display: time.datetime(&bounds.starts_at),
                ends_at_display: time.datetime(&bounds.ends_at),
            },
        )
        .collect();
    // 日周窗口共享配置版本，普通请求的消费累计不会让预览失效
    let revision = services
        .client_keys()
        .budget_window(&id, ClientKeyBudgetWindowPeriod::Weekly)
        .await?
        .revision;
    Ok(AdminResponse::new(
        StatusCode::OK,
        KeyAlignmentPreview { revision, windows },
    ))
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AlignKeyBudgetRequest {
    id: String,
    account_id: String,
    window_key: String,
    starts_at: DateTime<Utc>,
    ends_at: DateTime<Utc>,
    revision: u64,
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = KEY_BUDGET_ALIGNMENT_PATH, operation_id = "align_key_budget",
    request_body = AlignKeyBudgetRequest,
    responses((status = 200, body = u64, content_type = "application/json"))
))]
async fn align<S: SessionState>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(input): AdminJson<AlignKeyBudgetRequest>,
) -> Result<impl IntoResponse, AdminError> {
    let services = state.admin_services();
    let id = key_id(input.id)?;
    let reference = reference_windows(services, &id, input.account_id)
        .await?
        .into_iter()
        .find(|reference| {
            reference.key == input.window_key
                && reference.bounds.starts_at == input.starts_at
                && reference.bounds.ends_at == input.ends_at
        })
        .ok_or(InputError::ReferenceWindowChanged)?;
    let revision = services
        .client_keys()
        .set_budget_window(
            &auth.context().mutation_context(),
            SetClientKeyBudgetWindow {
                id,
                period: reference.period,
                expected_revision: input.revision,
                window: Some(reference.bounds),
            },
            ClientKeyBudgetMutationOrigin::Admin,
        )
        .await?;
    Ok(AdminResponse::new(StatusCode::OK, revision))
}

#[cfg(feature = "openapi")]
pub(crate) fn openapi() -> utoipa::openapi::OpenApi {
    #[derive(utoipa::OpenApi)]
    #[openapi(
        paths(accounts, statistics, models, preview, align),
        components(schemas(KeyUsageMetric))
    )]
    struct Api;
    <Api as utoipa::OpenApi>::openapi()
}
