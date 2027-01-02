//! 账号出站代理管理的 HTTP 请求校验、路由与展示投影

use crate::SessionState;

use axum::{
    Router,
    extract::State,
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
};
use gateway_admin::model::problem::{InputError, ProxyError};
use gateway_admin::model::{
    AdminError as ServiceError, Revision,
    proxies::{
        DeleteProxy, NewProxy, ProxyAccountListQuery, ProxyDisabledPolicy, ProxyListQuery,
        ProxyMutation, ProxyRecord, ProxyTestResult, ProxyTestTargets, TestProxy, UpdateProxy,
    },
};
use serde::{Deserialize, Serialize};

use super::{
    AdminAuth, AdminError, AdminJson, AdminQuery, AdminResponse, PageMeta,
    account_groups::AccountGroupRefView,
    wire::{BatchView, ConfigRevisionData, batch_response},
};

#[derive(Debug)]
struct ProxyUrl(Option<gateway_core::account::OutboundProxy>);

impl<'de> Deserialize<'de> for ProxyUrl {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        if value.is_empty() {
            return Ok(Self(None));
        }
        gateway_core::account::OutboundProxy::parse(&value)
            .map(|proxy| Self(Some(proxy)))
            .map_err(serde::de::Error::custom)
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::IntoParams), into_params(parameter_in = Query))]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ListQuery {
    page: Option<u32>,
    page_size: Option<u16>,
    search: Option<String>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::IntoParams), into_params(parameter_in = Query))]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AccountsQuery {
    proxy_id: String,
    page: Option<u32>,
    page_size: Option<u16>,
    search: Option<String>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RemoveProxyAccountRequest {
    proxy_id: String,
    account_id: String,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CreateProxyRequest {
    #[serde(default)]
    max_websocket_connections: u32,
    #[serde(default)]
    auto_location: bool,
    location: Option<gateway_core::account::RequestLocation>,
    name: String,
    #[cfg_attr(feature = "openapi", schema(value_type = String))]
    proxy_url: ProxyUrl,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UpdateProxyRequest {
    max_websocket_connections: Option<u32>,
    enabled: Option<bool>,
    disabled_policy: Option<ProxyDisabledPolicy>,
    auto_location: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_location_update")]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<gateway_core::account::RequestLocation>))]
    location: Option<Option<gateway_core::account::RequestLocation>>,
    id: String,
    revision: u64,
    name: String,
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>))]
    proxy_url: Option<ProxyUrl>,
}

fn deserialize_location_update<'de, D>(
    deserializer: D,
) -> Result<Option<Option<gateway_core::account::RequestLocation>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::deserialize(deserializer).map(Some)
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DeleteProxyRequest {
    id: String,
    revision: u64,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TestProxyRequest {
    id: String,
    revision: u64,
    #[serde(default)]
    detect_location: bool,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ProbeProxyRequest {
    #[serde(default)]
    use_deployment_proxy: bool,
    #[serde(default)]
    detect_location: bool,
    #[cfg_attr(feature = "openapi", schema(value_type = String))]
    proxy_url: ProxyUrl,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ProxyTestView {
    location: gateway_admin::model::proxies::ProxyLocationDetection,
    success: bool,
    latency_ms: u64,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    exit_ip: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    exit_ipv4: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    exit_ipv6: Option<String>,
    message: String,
}

impl From<ProxyTestResult> for ProxyTestView {
    fn from(result: ProxyTestResult) -> Self {
        Self {
            location: result.location,
            success: result.success,
            latency_ms: result.latency_ms,
            exit_ip: result.exit_ip.map(|ip| ip.to_string()),
            exit_ipv4: result.exit_ipv4.map(|ip| ip.to_string()),
            exit_ipv6: result.exit_ipv6.map(|ip| ip.to_string()),
            message: result.message,
        }
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ProxyAccountView {
    #[cfg_attr(feature = "openapi", schema(required = true))]
    platform_icon: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    upstream: Option<super::accounts::AccountUpstreamInfoView>,
    id: String,
    name: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    email: Option<String>,
    provider: String,
    authentication_kind: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    plan_type: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    plan_type_display: Option<String>,
    groups: Vec<AccountGroupRefView>,
    enabled: bool,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ProxyView {
    max_websocket_connections: u32,
    enabled: bool,
    disabled_policy: ProxyDisabledPolicy,
    auto_location: bool,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    detected_location: Option<gateway_admin::model::proxies::DetectedProxyLocation>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    location: Option<gateway_core::account::RequestLocation>,
    id: String,
    name: String,
    endpoint: String,
    has_authentication: bool,
    revision: u64,
    account_count: u64,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    last_test_at: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    last_test_at_display: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    last_test: Option<ProxyTestView>,
    created_at: String,
    created_at_display: String,
    updated_at: String,
    updated_at_display: String,
}

impl From<(ProxyRecord, crate::time::TimePresenter)> for ProxyView {
    fn from((record, time): (ProxyRecord, crate::time::TimePresenter)) -> Self {
        let endpoint = record.proxy.endpoint();
        Self {
            auto_location: record.auto_location,
            max_websocket_connections: record.proxy.max_websocket_connections(),
            enabled: record.enabled,
            disabled_policy: record.disabled_policy,
            detected_location: record.detected_location,
            location: record.location,
            id: record.id,
            name: record.name,
            has_authentication: record.proxy.expose_url() != endpoint,
            endpoint,
            revision: record.revision.get(),
            account_count: record.account_count,
            last_test_at_display: record
                .last_test_at
                .as_ref()
                .map(|value| time.datetime(value)),
            last_test_at: record.last_test_at.map(|at| at.to_rfc3339()),
            last_test: record.last_test.map(Into::into),
            created_at_display: time.datetime(&record.created_at),
            created_at: record.created_at.to_rfc3339(),
            updated_at_display: time.datetime(&record.updated_at),
            updated_at: record.updated_at.to_rfc3339(),
        }
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Serialize)]
struct ProxyPageView {
    items: Vec<ProxyView>,
    page: PageMeta,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Serialize)]
struct ProxyAccountPageView {
    items: Vec<ProxyAccountView>,
    page: PageMeta,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ProxyMutationView {
    record: ProxyView,
    config_revision: u64,
}

impl From<(ProxyMutation, crate::time::TimePresenter)> for ProxyMutationView {
    fn from((value, time): (ProxyMutation, crate::time::TimePresenter)) -> Self {
        Self {
            record: ProxyView::from((value.record, time)),
            config_revision: value.config_revision.get(),
        }
    }
}

const LIST_PROXIES_PATH: &str = "/api/admin/proxies";
const LIST_PROXY_ACCOUNTS_PATH: &str = "/api/admin/proxies/accounts";
const REMOVE_PROXY_ACCOUNT_PATH: &str = "/api/admin/proxies/accounts/remove";
const CREATE_PROXIES_PATH: &str = "/api/admin/proxies/create";
const UPDATE_PROXY_PATH: &str = "/api/admin/proxies/update";
const DELETE_PROXIES_PATH: &str = "/api/admin/proxies/delete";
const TEST_PROXIES_PATH: &str = "/api/admin/proxies/test";
const PROBE_PROXY_PATH: &str = "/api/admin/proxies/probe";
const PROXY_TEST_TARGETS_PATH: &str = "/api/admin/proxies/targets";
const TEST_PROXY_TARGETS_PATH: &str = "/api/admin/proxies/targets/test";

pub fn router<S>() -> Router<S>
where
    S: SessionState + Clone + Send + Sync + 'static,
{
    Router::new()
        .route(LIST_PROXIES_PATH, get(list::<S>))
        .route(LIST_PROXY_ACCOUNTS_PATH, get(list_accounts::<S>))
        .route(REMOVE_PROXY_ACCOUNT_PATH, post(remove_account::<S>))
        .route(CREATE_PROXIES_PATH, post(create::<S>))
        .route(UPDATE_PROXY_PATH, post(update::<S>))
        .route(DELETE_PROXIES_PATH, post(delete::<S>))
        .route(TEST_PROXIES_PATH, post(test_proxies::<S>))
        .route(PROBE_PROXY_PATH, post(probe::<S>))
        .route(
            PROXY_TEST_TARGETS_PATH,
            get(test_targets::<S>).post(replace_test_targets::<S>),
        )
        .route(TEST_PROXY_TARGETS_PATH, post(test_proxy_targets::<S>))
}

fn revision(value: u64) -> Result<Revision, InputError> {
    if value > i64::MAX as u64 {
        return Err(InputError::ProxyRevisionInvalid);
    }
    Revision::new(value).map_err(|_| InputError::ProxyRevisionInvalid)
}

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = LIST_PROXIES_PATH, operation_id = "list_proxies",
    params(ListQuery),
    responses((status = 200, body = ProxyPageView))
))]
async fn list<S>(
    _: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<ListQuery>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let result = state
        .admin_services()
        .proxies()
        .list(ProxyListQuery {
            page: query.page.unwrap_or(1),
            page_size: crate::validation::page_size(query.page_size.unwrap_or(20))?,
            search: query.search.unwrap_or_default().trim().to_owned(),
        })
        .await?;
    let total_pages = result.total.div_ceil(u64::from(result.page_size));
    Ok(AdminResponse::new(
        StatusCode::OK,
        ProxyPageView {
            items: result
                .items
                .into_iter()
                .map(|value| ProxyView::from((value, time)))
                .collect(),
            page: PageMeta::new(
                result.page,
                u32::from(result.page_size),
                result.total,
                u32::try_from(total_pages).unwrap_or(u32::MAX),
            ),
        },
    ))
}

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = LIST_PROXY_ACCOUNTS_PATH, operation_id = "list_proxy_accounts",
    params(AccountsQuery),
    responses((status = 200, body = ProxyAccountPageView))
))]
async fn list_accounts<S>(
    _: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<AccountsQuery>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let result = state
        .admin_services()
        .proxies()
        .list_accounts(ProxyAccountListQuery {
            proxy_id: query.proxy_id,
            page: query.page.unwrap_or(1),
            page_size: crate::validation::page_size(query.page_size.unwrap_or(20))?,
            search: query.search.unwrap_or_default().trim().to_owned(),
        })
        .await?;
    let total_pages = result.total.div_ceil(u64::from(result.page_size));
    Ok(AdminResponse::new(
        StatusCode::OK,
        ProxyAccountPageView {
            items: result
                .items
                .into_iter()
                .map(|account| ProxyAccountView {
                    platform_icon: account.platform_icon,
                    upstream: account.upstream.map(|info| {
                        super::accounts::upstream_info_view(
                            info,
                            chrono::Utc::now(),
                            crate::time::TimePresenter::new(state.admin_services().timezone()),
                        )
                    }),
                    id: account.id,
                    name: account.name,
                    email: account.email,
                    provider: account.provider_kind,
                    authentication_kind: account.authentication_kind,
                    plan_type: account.plan_type,
                    plan_type_display: account.plan_type_display,
                    groups: account
                        .groups
                        .into_iter()
                        .map(AccountGroupRefView::from)
                        .collect(),
                    enabled: account.enabled,
                })
                .collect(),
            page: PageMeta::new(
                result.page,
                u32::from(result.page_size),
                result.total,
                u32::try_from(total_pages).unwrap_or(u32::MAX),
            ),
        },
    ))
}

#[cfg_attr(feature = "openapi", derive(utoipa::IntoParams), into_params(parameter_in = Query))]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CreateOptions {
    #[serde(default)]
    test_after_create: bool,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Serialize)]
struct CreatedProxyView {
    #[serde(flatten)]
    mutation: ProxyMutationView,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(nullable = false))]
    test: Option<BatchView<ProxyView>>,
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = CREATE_PROXIES_PATH, operation_id = "create_proxies",
    params(CreateOptions), request_body = Vec<CreateProxyRequest>,
    responses((status = 200, body = super::wire::BatchResponse<CreatedProxyView>))
))]
async fn create<S>(
    auth: AdminAuth,
    AdminQuery(options): AdminQuery<CreateOptions>,
    State(state): State<S>,
    AdminJson(requests): AdminJson<Vec<serde_json::Value>>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let commands = requests
        .into_iter()
        .map(|value| {
            // 每项单独解码，格式错误只拒绝当前项，错误文案不能回显代理认证
            let request: CreateProxyRequest =
                serde_json::from_value(value).map_err(|_| InputError::ProxyFormatInvalid)?;
            let proxy = request.proxy_url.0.ok_or(InputError::ProxyUrlRequired)?;
            Ok(NewProxy {
                auto_location: request.auto_location,
                test: None,
                location: request.location,
                name: request.name,
                proxy: proxy.with_max_websocket_connections(request.max_websocket_connections),
            })
        })
        .collect();
    let results = state
        .admin_services()
        .proxies()
        .create_batch(
            commands,
            options.test_after_create,
            &auth.context().mutation_context(),
        )
        .await?;
    Ok(batch_response(results, |created| CreatedProxyView {
        mutation: ProxyMutationView::from((created.mutation, time)),
        test: created
            .test
            .map(|test| BatchView::project(test, |record| ProxyView::from((record, time)))),
    }))
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = REMOVE_PROXY_ACCOUNT_PATH, operation_id = "remove_proxy_account",
    request_body = RemoveProxyAccountRequest,
    responses((status = 200, body = ConfigRevisionData))
))]
async fn remove_account<S>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<RemoveProxyAccountRequest>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let revision = state
        .admin_services()
        .proxies()
        .remove_account(
            &request.proxy_id,
            &request.account_id,
            &auth.context().mutation_context(),
        )
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        ConfigRevisionData {
            config_revision: revision,
        },
    ))
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = UPDATE_PROXY_PATH, operation_id = "update_proxy",
    request_body = UpdateProxyRequest,
    responses((status = 200, body = ProxyMutationView))
))]
async fn update<S>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<UpdateProxyRequest>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let proxy = request
        .proxy_url
        .map(|value| {
            value
                .0
                .ok_or_else(|| AdminError::required_field("proxyUrl"))
        })
        .transpose()?;
    let result = state
        .admin_services()
        .proxies()
        .update(
            UpdateProxy {
                max_websocket_connections: request.max_websocket_connections,
                enabled: request.enabled,
                disabled_policy: request.disabled_policy,
                auto_location: request.auto_location,
                test: None,
                location: request.location,
                id: request.id,
                revision: revision(request.revision)?,
                name: request.name,
                proxy,
            },
            &auth.context().mutation_context(),
        )
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        ProxyMutationView::from((result, time)),
    ))
}

fn decode_targets<T: serde::de::DeserializeOwned, C>(
    requests: Vec<serde_json::Value>,
    command: impl Fn(T) -> Result<C, ServiceError>,
) -> Result<Vec<Result<C, ServiceError>>, AdminError> {
    // 无效版本或多余字段也不能掩盖重复 ID，否则同一代理的另一项仍会生效
    let mut ids = std::collections::HashSet::new();
    for request in &requests {
        if let Some(id) = request.get("id").and_then(serde_json::Value::as_str)
            && !ids.insert(id)
        {
            return Err(ProxyError::BatchDuplicate.into());
        }
    }
    Ok(requests
        .into_iter()
        .map(|value| {
            if !value.is_object() {
                return Err(InputError::ProxyFormatInvalid.into());
            }
            let request =
                serde_json::from_value(value).map_err(|_| InputError::ProxyFormatInvalid)?;
            command(request)
        })
        .collect())
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = DELETE_PROXIES_PATH, operation_id = "delete_proxies",
    request_body = Vec<DeleteProxyRequest>,
    responses((status = 200, body = super::wire::BatchResponse<ConfigRevisionData>))
))]
async fn delete<S>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(requests): AdminJson<Vec<serde_json::Value>>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let commands = decode_targets(requests, |request: DeleteProxyRequest| {
        Ok(DeleteProxy {
            id: request.id,
            revision: revision(request.revision)?,
        })
    })?;
    let results = state
        .admin_services()
        .proxies()
        .delete_batch(commands, &auth.context().mutation_context())
        .await?;
    Ok(batch_response(results, |config_revision| {
        ConfigRevisionData { config_revision }
    }))
}

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = PROXY_TEST_TARGETS_PATH, operation_id = "get_proxy_test_targets",
    responses((status = 200, body = ProxyTestTargets))
))]
async fn test_targets<S>(
    _: AdminAuth,
    State(state): State<S>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let targets = state.admin_services().proxies().test_targets().await?;
    Ok(AdminResponse::new(StatusCode::OK, targets))
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = PROXY_TEST_TARGETS_PATH, operation_id = "save_proxy_test_targets",
    request_body = ProxyTestTargets,
    responses((status = 200, body = ProxyTestTargets))
))]
async fn replace_test_targets<S>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(settings): AdminJson<ProxyTestTargets>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let targets = state
        .admin_services()
        .proxies()
        .replace_test_targets(settings, &auth.context().mutation_context())
        .await?;
    Ok(AdminResponse::new(StatusCode::OK, targets))
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ProxyTargetTestRequest {
    proxy_ids: Vec<String>,
    target_name: String,
    #[cfg_attr(feature = "openapi", schema(value_type = u64, minimum = 1))]
    revision: Revision,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ProxyTargetTestView {
    proxy_name: String,
    result: gateway_admin::model::proxies::TargetProbeResult,
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = TEST_PROXY_TARGETS_PATH,
    request_body = ProxyTargetTestRequest,
    responses((status = 200, body = super::wire::BatchResponse<ProxyTargetTestView>))
))]
async fn test_proxy_targets<S: SessionState + Send + Sync>(
    _: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<ProxyTargetTestRequest>,
) -> Result<impl IntoResponse, AdminError> {
    let results = state
        .admin_services()
        .proxies()
        .test_target_batch(request.proxy_ids, &request.target_name, request.revision)
        .await?;
    Ok(batch_response(results, |(proxy_name, result)| {
        ProxyTargetTestView { proxy_name, result }
    }))
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = PROBE_PROXY_PATH, operation_id = "probe_proxy",
    request_body = ProbeProxyRequest,
    responses((status = 200, body = ProxyTestView))
))]
async fn probe<S>(
    _: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<ProbeProxyRequest>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    use gateway_admin::ports::proxy::ProbeRoute;
    let route = match (request.proxy_url.0.as_ref(), request.use_deployment_proxy) {
        (Some(_), true) => {
            return Err(InputError::ProxyRouteConflict.into());
        }
        (Some(proxy), false) => ProbeRoute::Proxy(proxy),
        (None, true) => ProbeRoute::Deployment,
        (None, false) => ProbeRoute::Direct,
    };
    let result = state
        .admin_services()
        .proxies()
        .probe(route, request.detect_location)
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        ProxyTestView::from(result),
    ))
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = TEST_PROXIES_PATH,
    request_body = Vec<TestProxyRequest>,
    responses((status = 200, body = super::wire::BatchResponse<ProxyView>))
))]
async fn test_proxies<S>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(requests): AdminJson<Vec<serde_json::Value>>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let commands = decode_targets(requests, |request: TestProxyRequest| {
        Ok(TestProxy {
            id: request.id,
            revision: revision(request.revision)?,
            detect_location: request.detect_location,
        })
    })?;
    let results = state
        .admin_services()
        .proxies()
        .test_batch(commands, &auth.context().mutation_context())
        .await?;
    Ok(batch_response(results, |value| {
        ProxyView::from((value, time))
    }))
}

#[cfg(feature = "openapi")]
pub(crate) fn openapi() -> utoipa::openapi::OpenApi {
    #[derive(utoipa::OpenApi)]
    #[openapi(paths(
        list,
        list_accounts,
        remove_account,
        create,
        update,
        delete,
        test_proxies,
        probe,
        test_targets,
        replace_test_targets,
        test_proxy_targets
    ))]
    struct Api;
    <Api as utoipa::OpenApi>::openapi()
}
