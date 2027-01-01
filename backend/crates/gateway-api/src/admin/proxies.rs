//! 账号出站代理管理的 HTTP 请求校验、路由与展示投影

use crate::SessionState;

use axum::{
    Router,
    extract::State,
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
};
use gateway_admin::model::{
    AdminError as ServiceError, PageSize, Revision,
    proxies::{
        DeleteProxy, NewProxy, ProxyAccountListQuery, ProxyBatchResult, ProxyListQuery,
        ProxyMutation, ProxyRecord, ProxyTestResult, ProxyTestTargets, TestProxy, UpdateProxy,
    },
};
use serde::{Deserialize, Serialize};

use super::{
    AdminAuth, AdminEnvelope, AdminError, AdminJson, AdminQuery, AdminResponse, PageMeta,
    accounts::AccountGroupRefView,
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

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ListQuery {
    page: Option<u32>,
    page_size: Option<u16>,
    search: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AccountsQuery {
    proxy_id: String,
    page: Option<u32>,
    page_size: Option<u16>,
    search: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged, rename_all_fields = "camelCase", deny_unknown_fields)]
enum RemoveAccountRequest {
    Single {
        proxy_id: String,
        account_id: String,
    },
    Batch {
        proxy_id: String,
        account_ids: Vec<String>,
    },
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CreateRequest {
    #[serde(default)]
    max_websocket_connections: u32,
    #[serde(default)]
    auto_location: bool,
    location: Option<gateway_core::account::RequestLocation>,
    name: String,
    proxy_url: ProxyUrl,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UpdateRequest {
    block_fallback_when_disabled: Option<bool>,
    max_websocket_connections: Option<u32>,
    enabled: Option<bool>,
    auto_location: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_location_update")]
    location: Option<Option<gateway_core::account::RequestLocation>>,
    id: String,
    revision: u64,
    name: String,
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

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DeleteRequest {
    id: String,
    revision: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TestRequest {
    id: String,
    revision: u64,
    #[serde(default)]
    detect_location: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ProbeRequest {
    #[serde(default)]
    use_deployment_proxy: bool,
    #[serde(default)]
    detect_location: bool,
    proxy_url: ProxyUrl,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ProxyTestView {
    location: gateway_admin::model::proxies::ProxyLocationDetection,
    success: bool,
    latency_ms: u64,
    exit_ip: Option<String>,
    exit_ipv4: Option<String>,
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

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ProxyAccountView {
    platform_icon: Option<String>,
    upstream: Option<super::accounts::AccountUpstreamInfoView>,
    id: String,
    name: String,
    email: Option<String>,
    provider: String,
    authentication_kind: String,
    plan_type: Option<String>,
    plan_type_display: Option<String>,
    groups: Vec<AccountGroupRefView>,
    enabled: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ProxyView {
    block_fallback_when_disabled: bool,
    max_websocket_connections: u32,
    enabled: bool,
    auto_location: bool,
    detected_location: Option<gateway_admin::model::proxies::DetectedProxyLocation>,
    location: Option<gateway_core::account::RequestLocation>,
    id: String,
    name: String,
    endpoint: String,
    has_authentication: bool,
    revision: u64,
    account_count: u64,
    last_test_at: Option<String>,
    last_test_at_display: Option<String>,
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
            block_fallback_when_disabled: record.block_fallback_when_disabled,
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

#[derive(Serialize)]
struct ProxyPageView {
    items: Vec<ProxyView>,
    page: PageMeta,
}

#[derive(Serialize)]
struct ProxyAccountPageView {
    items: Vec<ProxyAccountView>,
    page: PageMeta,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MutationView {
    record: ProxyView,
    config_revision: u64,
}

impl From<(ProxyMutation, crate::time::TimePresenter)> for MutationView {
    fn from((value, time): (ProxyMutation, crate::time::TimePresenter)) -> Self {
        Self {
            record: ProxyView::from((value.record, time)),
            config_revision: value.config_revision.get(),
        }
    }
}

pub fn router<S>() -> Router<S>
where
    S: SessionState + Clone + Send + Sync + 'static,
{
    Router::new()
        .route("/api/admin/proxies", get(list::<S>))
        .route("/api/admin/proxies/accounts", get(list_accounts::<S>))
        .route(
            "/api/admin/proxies/accounts/remove",
            post(remove_account::<S>),
        )
        .route("/api/admin/proxies/create", post(create::<S>))
        .route("/api/admin/proxies/update", post(update::<S>))
        .route("/api/admin/proxies/delete", post(delete::<S>))
        .route("/api/admin/proxies/test", post(test::<S>))
        .route("/api/admin/proxies/probe", post(probe::<S>))
        .route(
            "/api/admin/proxies/targets",
            get(test_targets::<S>).post(replace_test_targets::<S>),
        )
        .route("/api/admin/proxies/targets/test", post(test_target::<S>))
}

fn revision(value: u64) -> Result<Revision, AdminError> {
    if value > i64::MAX as u64 {
        return Err(AdminError::bad_request("代理版本不合法"));
    }
    Revision::new(value).map_err(|_| AdminError::bad_request("代理版本不合法"))
}

fn map_error(error: gateway_admin::model::AdminError) -> AdminError {
    super::wire::map_admin_service_error(error)
}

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
            page_size: PageSize::new(query.page_size.unwrap_or(20))
                .map_err(|_| AdminError::bad_request("分页大小不合法"))?,
            search: query.search.unwrap_or_default().trim().to_owned(),
        })
        .await
        .map_err(map_error)?;
    let total_pages = result.total.div_ceil(u64::from(result.page_size));
    Ok(AdminResponse::new(
        StatusCode::OK,
        AdminEnvelope::ok(ProxyPageView {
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
        }),
    ))
}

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
            page_size: PageSize::new(query.page_size.unwrap_or(20))
                .map_err(|_| AdminError::bad_request("分页大小不合法"))?,
            search: query.search.unwrap_or_default().trim().to_owned(),
        })
        .await
        .map_err(map_error)?;
    let total_pages = result.total.div_ceil(u64::from(result.page_size));
    Ok(AdminResponse::new(
        StatusCode::OK,
        AdminEnvelope::ok(ProxyAccountPageView {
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
        }),
    ))
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
enum BatchView<T> {
    Succeeded {
        data: T,
    },
    Failed {
        #[serde(rename = "httpStatus")]
        http_status: u16,
        #[serde(flatten)]
        error: super::wire::AdminErrorBody,
    },
    Skipped,
}

fn batch_response<T, V: Serialize>(
    results: Vec<ProxyBatchResult<T>>,
    project: impl Fn(T) -> V,
) -> axum::response::Response {
    let diagnostic = results.iter().find_map(|result| match result {
        ProxyBatchResult::Completed(Err(error)) if error.error_details().is_some() => {
            Some(error.clone())
        }
        _ => None,
    });
    let items: Vec<BatchView<V>> = results
        .into_iter()
        .map(|result| match result {
            ProxyBatchResult::Completed(Ok(value)) => BatchView::Succeeded {
                data: project(value),
            },
            ProxyBatchResult::Completed(Err(error)) => {
                let (http_status, error) = map_error(error).into_batch_error();
                BatchView::Failed { http_status, error }
            }
            ProxyBatchResult::Skipped => BatchView::Skipped,
        })
        .collect();
    let mut response = AdminResponse::new(StatusCode::OK, AdminEnvelope::ok(items)).into_response();
    if let Some(diagnostic) = diagnostic {
        response.extensions_mut().insert(diagnostic);
    }
    response
}

async fn create<S>(
    auth: AdminAuth,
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
            let request: CreateRequest = serde_json::from_value(value)
                .map_err(|_| ServiceError::invalid("代理参数格式不正确"))?;
            let proxy = request
                .proxy_url
                .0
                .ok_or_else(|| ServiceError::invalid("代理 URL 不能为空"))?;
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
        .create_batch(commands, &auth.context().mutation_context())
        .await
        .map_err(map_error)?;
    Ok(batch_response(results, |value| {
        MutationView::from((value, time))
    }))
}

async fn remove_account<S>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<RemoveAccountRequest>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let (proxy_id, account_ids) = match request {
        RemoveAccountRequest::Single {
            proxy_id,
            account_id,
        } => (proxy_id, vec![account_id]),
        RemoveAccountRequest::Batch {
            proxy_id,
            account_ids,
        } => (proxy_id, account_ids),
    };
    let revision = state
        .admin_services()
        .proxies()
        .remove_accounts(&proxy_id, account_ids, &auth.context().mutation_context())
        .await
        .map_err(map_error)?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        AdminEnvelope::ok(serde_json::json!({"configRevision": revision.get()})),
    ))
}

async fn update<S>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<UpdateRequest>,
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
                .ok_or_else(|| AdminError::bad_request("代理 URL 不能为空"))
        })
        .transpose()?;
    let result = state
        .admin_services()
        .proxies()
        .update(
            UpdateProxy {
                max_websocket_connections: request.max_websocket_connections,
                enabled: request.enabled,
                block_fallback_when_disabled: request.block_fallback_when_disabled,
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
        .await
        .map_err(map_error)?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        AdminEnvelope::ok(MutationView::from((result, time))),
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
            return Err(AdminError::bad_request("批量操作不能包含重复代理"));
        }
    }
    Ok(requests
        .into_iter()
        .map(|value| {
            if !value.is_object() {
                return Err(ServiceError::invalid("代理参数格式不正确"));
            }
            let request = serde_json::from_value(value)
                .map_err(|_| ServiceError::invalid("代理参数格式不正确"))?;
            command(request)
        })
        .collect())
}

async fn delete<S>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(requests): AdminJson<Vec<serde_json::Value>>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let commands = decode_targets(requests, |request: DeleteRequest| {
        Ok(DeleteProxy {
            id: request.id,
            revision: revision(request.revision)
                .map_err(|error| ServiceError::invalid(error.to_string()))?,
        })
    })?;
    let results = state
        .admin_services()
        .proxies()
        .delete_batch(commands, &auth.context().mutation_context())
        .await
        .map_err(map_error)?;
    Ok(batch_response(
        results,
        |revision| serde_json::json!({"configRevision": revision.get()}),
    ))
}

async fn test_targets<S>(
    _: AdminAuth,
    State(state): State<S>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let targets = state
        .admin_services()
        .proxies()
        .test_targets()
        .await
        .map_err(map_error)?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        AdminEnvelope::ok(targets),
    ))
}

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
        .await
        .map_err(map_error)?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        AdminEnvelope::ok(targets),
    ))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TargetTestRequest {
    proxy_id: String,
    target_name: String,
    revision: Revision,
}

async fn test_target<S>(
    _: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<TargetTestRequest>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let (proxy_name, result) = state
        .admin_services()
        .proxies()
        .test_target(&request.proxy_id, &request.target_name, request.revision)
        .await
        .map_err(map_error)?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        AdminEnvelope::ok(serde_json::json!({
            "proxyName": proxy_name, "result": result,
        })),
    ))
}

async fn probe<S>(
    _: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<ProbeRequest>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    use gateway_admin::ports::proxy::ProbeRoute;
    let route = match (request.proxy_url.0.as_ref(), request.use_deployment_proxy) {
        (Some(_), true) => {
            return Err(AdminError::bad_request(
                "指定代理地址时不能同时选择部署默认出口",
            ));
        }
        (Some(proxy), false) => ProbeRoute::Proxy(proxy),
        (None, true) => ProbeRoute::Deployment,
        (None, false) => ProbeRoute::Direct,
    };
    let result = state
        .admin_services()
        .proxies()
        .probe(route, request.detect_location)
        .await
        .map_err(map_error)?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        AdminEnvelope::ok(ProxyTestView::from(result)),
    ))
}

async fn test<S>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(requests): AdminJson<Vec<serde_json::Value>>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let commands = decode_targets(requests, |request: TestRequest| {
        Ok(TestProxy {
            id: request.id,
            revision: revision(request.revision)
                .map_err(|error| ServiceError::invalid(error.to_string()))?,
            detect_location: request.detect_location,
        })
    })?;
    let results = state
        .admin_services()
        .proxies()
        .test_batch(commands, &auth.context().mutation_context())
        .await
        .map_err(map_error)?;
    Ok(batch_response(results, |value| {
        ProxyView::from((value, time))
    }))
}
