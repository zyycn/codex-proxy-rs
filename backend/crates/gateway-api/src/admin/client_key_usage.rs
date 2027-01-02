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

pub(super) fn router<S: SessionState + Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route(
            "/api/admin/client-keys/budget-reference-accounts",
            get(accounts::<S>),
        )
        .route("/api/admin/client-keys/statistics", get(statistics::<S>))
        .route("/api/admin/client-keys/statistics/models", get(models::<S>))
        .route(
            "/api/admin/client-keys/budget-alignment",
            get(preview::<S>).post(align::<S>),
        )
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StatisticsQuery {
    id: String,
    period: Option<String>,
    #[serde(default)]
    metric: KeyUsageMetric,
    as_of: Option<i64>,
}

fn key_id(value: String) -> Result<ClientApiKeyId, AdminError> {
    ClientApiKeyId::new(value).map_err(|_| AdminError::invalid_field("id"))
}

#[derive(Serialize)]
struct Statistics {
    budget: ClientBudgetView,
    dates: Vec<chrono::NaiveDate>,
    #[serde(rename = "asOf")]
    as_of: i64,
    #[serde(flatten)]
    overview: KeyStatisticsOverview,
}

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
        Statistics {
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
    if !matches!(period, "7d" | "30d") {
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AccountSearch {
    id: String,
    #[serde(default)]
    search: String,
    #[serde(default)]
    cursor: String,
}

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

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ReferenceQuery {
    id: String,
    account_id: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ReferenceWindow {
    key: String,
    label: String,
    period: &'static str,
    starts_at: DateTime<Utc>,
    ends_at: DateTime<Utc>,
    starts_at_display: String,
    ends_at_display: String,
}

#[derive(Serialize)]
struct Preview {
    revision: u64,
    windows: Vec<ReferenceWindow>,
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
             }| ReferenceWindow {
                key,
                label,
                period: period.as_str(),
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
        Preview { revision, windows },
    ))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AlignRequest {
    id: String,
    account_id: String,
    window_key: String,
    starts_at: DateTime<Utc>,
    ends_at: DateTime<Utc>,
    revision: u64,
}

async fn align<S: SessionState>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(input): AdminJson<AlignRequest>,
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
