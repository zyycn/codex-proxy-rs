//! 账号普通池并发明细的有界实时查询

use super::*;
use crate::SessionState;

#[cfg_attr(feature = "openapi", derive(utoipa::IntoParams), into_params(parameter_in = Query))]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Query {
    account_id: String,
    #[serde(default = "first_page")]
    page: u32,
    #[serde(default = "page_size")]
    page_size: u32,
}

const fn first_page() -> u32 {
    1
}
const fn page_size() -> u32 {
    20
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AccountConcurrencyEntry {
    lease_id: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    request_id: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    client_key_id: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    client_key_name: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    model: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    client_ip: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    started_at: Option<DateTime<Utc>>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    started_at_display: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    occupied_ms: Option<u64>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AccountConcurrencyPage {
    account_id: String,
    entries: Vec<AccountConcurrencyEntry>,
    total: u64,
    page: u32,
    page_size: u32,
    observed_at: DateTime<Utc>,
}

pub(super) const ACCOUNT_CONCURRENCY_PATH: &str = "/api/admin/accounts/concurrency";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = ACCOUNT_CONCURRENCY_PATH, params(Query),
    responses((status = 200, body = AccountConcurrencyPage))
))]
pub(super) async fn account_concurrency<S>(
    _auth: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<Query>,
) -> Result<Response, AdminError>
where
    S: SessionState + Send + Sync,
{
    require_account_id(&query.account_id, "accountId")?;
    let account_id = ProviderAccountId::new(query.account_id)
        .map_err(|_| AdminError::invalid_field("accountId"))?;
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let result = state
        .admin_services()
        .accounts()
        .concurrency(account_id.clone(), query.page, query.page_size)
        .await?;
    let observed_at = result.observed_at;
    let entries = result
        .entries
        .into_iter()
        .map(|entry| AccountConcurrencyEntry {
            lease_id: entry.lease_id,
            request_id: entry.request_id,
            client_key_id: entry.client_key_id,
            client_key_name: entry.client_key_name,
            model: entry.model,
            client_ip: entry.client_ip,
            started_at: entry.started_at,
            started_at_display: entry.started_at.map(|at| time.datetime(&at)),
            occupied_ms: entry
                .acquired_at
                .map(|at| u64::try_from((observed_at - at).num_milliseconds()).unwrap_or(0)),
        })
        .collect();
    let mut response = AdminResponse::new(
        StatusCode::OK,
        AccountConcurrencyPage {
            account_id: account_id.as_str().to_owned(),
            entries,
            total: result.total,
            page: query.page,
            page_size: query.page_size,
            observed_at,
        },
    )
    .into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}
