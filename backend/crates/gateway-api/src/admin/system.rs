//! 系统管理接口的查询与请求 wire contract
//!
//! 这里不依赖更新服务或进程控制；应用层通过窄端口提供系统操作事实

use crate::SessionState;
use gateway_admin::model::problem::CommonError;

use std::convert::Infallible;

use axum::{
    Router,
    extract::State,
    http::StatusCode,
    response::{
        IntoResponse,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{get, post},
};
use futures::{Stream, StreamExt};
use gateway_admin::model::system::{
    RelayProbeFailure, SystemOperationAccepted, SystemOperationKind, SystemOperationState,
    SystemOperationStatus, SystemRestartPlan, SystemUpdateChannel, SystemUpdateCheck,
    SystemUpdateDetail, SystemUpdateEvent, SystemUpdateEventLevel, SystemUpdatePolicy,
    SystemUpdateStatus, SystemVersion,
};
use serde::{Deserialize, Serialize};
#[cfg(feature = "openapi")]
use utoipa::{ToSchema, openapi::Ref};

use super::{AdminAuth, AdminError, AdminJson, AdminQuery, AdminResponse};

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RelayProbeRequest {
    target_instance_id: String,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RelayProbeView {
    source_instance_id: String,
    target_instance_id: String,
    elapsed_ms: u128,
    success: bool,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    failure: Option<RelayProbeFailure>,
}

/// 更新详情查询参数
#[cfg_attr(feature = "openapi", derive(utoipa::IntoParams), into_params(parameter_in = Query))]
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpdateDetailQuery {
    #[serde(default)]
    #[cfg_attr(feature = "openapi", param(required = false, default = false))]
    refresh: bool,
    #[serde(default)]
    #[cfg_attr(feature = "openapi", param(required = false, default = false))]
    summary_only: bool,
    channel: Option<SystemUpdateChannel>,
}

impl UpdateDetailQuery {
    #[must_use]
    pub const fn channel(&self) -> Option<SystemUpdateChannel> {
        self.channel
    }

    /// 摘要只读取发布索引；手动刷新有独立的最短间隔
    #[must_use]
    pub const fn check(&self) -> SystemUpdateCheck {
        if self.summary_only {
            SystemUpdateCheck::Summary
        } else if self.refresh {
            SystemUpdateCheck::Refresh
        } else {
            SystemUpdateCheck::Detail
        }
    }
}

/// 执行更新请求
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpdateRequest {
    target_version: String,
    channel: Option<SystemUpdateChannel>,
}

impl UpdateRequest {
    /// 取出确认的目标版本原值，由更新领域负责版本规范化和校验
    #[must_use]
    pub fn into_target_version(self) -> String {
        self.target_version
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SystemVersionView {
    version: String,
    instance_id: String,
    restart_supported: bool,
    git_sha: String,
    build_time: String,
    deployment_mode: String,
    deployment_mode_label: String,
    update_channel: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    latest_version: Option<String>,
    has_update: bool,
    update_cached: bool,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    update_warning: Option<String>,
}

impl From<SystemVersion> for SystemVersionView {
    fn from(version: SystemVersion) -> Self {
        Self {
            deployment_mode_label: deployment_mode_label(&version.deployment_mode).to_owned(),
            version: version.version,
            instance_id: version.instance_id,
            restart_supported: version.restart_supported,
            git_sha: version.git_sha,
            build_time: version.build_time,
            deployment_mode: version.deployment_mode,
            update_channel: version.update_channel,
            latest_version: version.latest_version,
            has_update: version.has_update,
            update_cached: version.update_cached,
            update_warning: version.update_warning,
        }
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SystemUpdateDetailView {
    policy: SystemUpdatePolicy,
    current_version: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    latest_version: Option<String>,
    has_update: bool,
    deployment_mode: String,
    deployment_mode_label: String,
    build_type: String,
    build_type_label: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    release_url: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    notes: Option<String>,
    cached: bool,
    update_supported: bool,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    unsupported_reason: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    warning: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    retry_at: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    retry_at_display: Option<String>,
}

impl From<(SystemUpdateDetail, crate::time::TimePresenter)> for SystemUpdateDetailView {
    fn from((detail, time): (SystemUpdateDetail, crate::time::TimePresenter)) -> Self {
        Self {
            deployment_mode_label: deployment_mode_label(&detail.deployment_mode).to_owned(),
            build_type_label: build_type_label(&detail.build_type),
            policy: detail.policy,
            current_version: detail.current_version,
            latest_version: detail.latest_version,
            has_update: detail.has_update,
            deployment_mode: detail.deployment_mode,
            build_type: detail.build_type,
            release_url: detail.release_url,
            notes: detail.notes,
            cached: detail.cached,
            update_supported: detail.update_supported,
            unsupported_reason: detail.unsupported_reason,
            warning: detail.warning,
            retry_at: detail.retry_at.map(|at| at.to_rfc3339()),
            retry_at_display: detail.retry_at.map(|at| time.label(at, "%m-%d %H:%M:%S")),
        }
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SystemOperationStateView {
    #[cfg_attr(feature = "openapi", schema(required = true))]
    operation_id: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true, value_type = Option<SystemOperationKind>))]
    kind: Option<&'static str>,
    #[cfg_attr(feature = "openapi", schema(value_type = SystemOperationStatus))]
    status: &'static str,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    target_version: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    message: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    error: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    started_at: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    started_at_display: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    finished_at: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    finished_at_display: Option<String>,
}

impl From<(SystemOperationState, crate::time::TimePresenter)> for SystemOperationStateView {
    fn from((operation, time): (SystemOperationState, crate::time::TimePresenter)) -> Self {
        Self {
            operation_id: operation.operation_id,
            kind: operation.kind.map(operation_kind_name),
            status: operation_status_name(operation.status),
            target_version: operation.target_version,
            message: operation.message,
            error: operation.error,
            started_at_display: operation
                .started_at
                .as_ref()
                .map(|value| time.datetime(value)),
            started_at: operation.started_at.map(|value| value.to_rfc3339()),
            finished_at_display: operation
                .finished_at
                .as_ref()
                .map(|value| time.datetime(value)),
            finished_at: operation.finished_at.map(|value| value.to_rfc3339()),
        }
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SystemUpdateStatusView {
    #[cfg_attr(feature = "openapi", schema(required = true))]
    previous_version: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    current_version: Option<String>,
    need_restart: bool,
    operation: SystemOperationStateView,
}

impl From<(SystemUpdateStatus, crate::time::TimePresenter)> for SystemUpdateStatusView {
    fn from((status, time): (SystemUpdateStatus, crate::time::TimePresenter)) -> Self {
        Self {
            previous_version: status.previous_version,
            current_version: status.current_version,
            need_restart: status.need_restart,
            operation: SystemOperationStateView::from((status.operation, time)),
        }
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct UpdateAcceptedView {
    operation_id: String,
    deployment_mode: String,
    message: String,
    target_version: String,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct RollbackAcceptedView {
    message: String,
    need_restart: bool,
    operation_id: String,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct RestartAcceptedView {
    message: String,
    operation_id: String,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SystemUpdateEventView {
    id: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    operation_id: Option<String>,
    #[cfg_attr(feature = "openapi", schema(value_type = SystemUpdateEventLevel))]
    level: &'static str,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    step: Option<String>,
    message: String,
    terminal: bool,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    progress_percent: Option<u8>,
    at: String,
    at_display: String,
}

#[cfg(feature = "openapi")]
pub(crate) fn openapi() -> utoipa::openapi::OpenApi {
    #[derive(utoipa::OpenApi)]
    // 请求体可省略，若提供 JSON 则须为对象，使用 Option<T> 会额外允许 null
    #[openapi(
        components(schemas(UpdateRequest, RestartRequest)),
        paths(
            version,
            file_log_metrics,
            probe_relay,
            update_detail,
            update_event_stream,
            perform_update,
            update_status,
            rollback,
            restart_plan,
            restart
        )
    )]
    struct Api;
    <Api as utoipa::OpenApi>::openapi()
}

/// 构造固定 GET/POST 系统管理路由
pub fn router<S>() -> Router<S>
where
    S: SessionState + Clone + Send + Sync + 'static,
{
    Router::new()
        .route(VERSION_PATH, get(version::<S>))
        .route(FILE_LOG_METRICS_PATH, get(file_log_metrics::<S>))
        .route(PROBE_RELAY_PATH, post(probe_relay::<S>))
        .route(UPDATE_DETAIL_PATH, get(update_detail::<S>))
        .route(UPDATE_EVENT_STREAM_PATH, get(update_event_stream::<S>))
        .route(PERFORM_UPDATE_PATH, post(perform_update::<S>))
        .route(UPDATE_STATUS_PATH, get(update_status::<S>))
        .route(ROLLBACK_PATH, post(rollback::<S>))
        .route(RESTART_PLAN_PATH, get(restart_plan::<S>))
        .route(RESTART_PATH, post(restart::<S>))
}

const PROBE_RELAY_PATH: &str = "/api/admin/system/relay/probe";

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = PROBE_RELAY_PATH,
    request_body = RelayProbeRequest,
    responses((status = 200, body = RelayProbeView))
))]
async fn probe_relay<S>(
    _auth: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<RelayProbeRequest>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let result = state
        .admin_services()
        .system()
        .probe_relay(&request.target_instance_id)
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        RelayProbeView {
            source_instance_id: result.source_instance_id,
            target_instance_id: result.target_instance_id,
            elapsed_ms: result.elapsed_ms,
            success: result.failure.is_none(),
            failure: result.failure,
        },
    ))
}

const FILE_LOG_METRICS_PATH: &str = "/api/admin/system/logging";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = FILE_LOG_METRICS_PATH,
    responses((status = 200, body = [gateway_admin::model::system::FileLogMetrics]))
))]
async fn file_log_metrics<S>(_auth: AdminAuth, State(state): State<S>) -> impl IntoResponse
where
    S: SessionState + Send + Sync,
{
    AdminResponse::new(
        StatusCode::OK,
        state.admin_services().system().file_log_metrics(),
    )
}

const VERSION_PATH: &str = "/api/admin/system/version";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = VERSION_PATH,
    operation_id = "system_version",
    responses((status = 200, body = SystemVersionView))
))]
async fn version<S>(
    _auth: AdminAuth,
    State(state): State<S>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let version = state.admin_services().system().version().await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        SystemVersionView::from(version),
    ))
}

const UPDATE_DETAIL_PATH: &str = "/api/admin/system/update/detail";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = UPDATE_DETAIL_PATH,
    operation_id = "system_update_detail",
    params(UpdateDetailQuery),
    responses((status = 200, body = SystemUpdateDetailView))
))]
async fn update_detail<S>(
    _auth: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<UpdateDetailQuery>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let detail = state
        .admin_services()
        .system()
        .update_detail(query.check(), query.channel())
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        SystemUpdateDetailView::from((
            detail,
            crate::time::TimePresenter::new(state.admin_services().timezone()),
        )),
    ))
}

pub(crate) const UPDATE_EVENT: &str = "update";
pub(crate) const UPDATE_EVENT_STREAM_PATH: &str = "/api/admin/system/update/events";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = UPDATE_EVENT_STREAM_PATH,
    operation_id = "system_update_events",
    responses((status = 200, body = SystemUpdateEventView, content_type = "text/event-stream"))
))]
async fn update_event_stream<S>(
    _auth: AdminAuth,
    State(state): State<S>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let stream = state
        .admin_services()
        .system()
        .update_events()
        .map(move |message| {
            let id = message.id.clone();
            let data = serde_json::json!(SystemUpdateEventView::from((message, time))).to_string();
            Ok(Event::default().event(UPDATE_EVENT).id(id).data(data))
        });
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

const PERFORM_UPDATE_PATH: &str = "/api/admin/system/update";

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = PERFORM_UPDATE_PATH,
    operation_id = "perform_system_update",
    request_body = ref(Ref::from_schema_name(UpdateRequest::name()).ref_location),
    responses((status = 202, body = UpdateAcceptedView))
))]
async fn perform_update<S>(
    _auth: AdminAuth,
    State(state): State<S>,
    payload: Option<AdminJson<UpdateRequest>>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let (target, channel) = payload.map_or((None, None), |AdminJson(value)| {
        (Some(value.target_version), value.channel)
    });
    let result = state
        .admin_services()
        .system()
        .perform_update(target, channel)
        .await?;
    let SystemOperationAccepted::Update {
        operation_id,
        deployment_mode,
        message,
        target_version,
    } = result
    else {
        return Err(CommonError::Internal.into());
    };
    Ok(AdminResponse::new(
        StatusCode::ACCEPTED,
        UpdateAcceptedView {
            operation_id,
            deployment_mode,
            message,
            target_version,
        },
    ))
}

const UPDATE_STATUS_PATH: &str = "/api/admin/system/update/status";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = UPDATE_STATUS_PATH,
    operation_id = "system_update_status",
    responses((status = 200, body = SystemUpdateStatusView))
))]
async fn update_status<S>(
    _auth: AdminAuth,
    State(state): State<S>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let status = state.admin_services().system().update_status().await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        SystemUpdateStatusView::from((status, time)),
    ))
}

const ROLLBACK_PATH: &str = "/api/admin/system/rollback";

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = ROLLBACK_PATH,
    operation_id = "system_rollback",
    responses((status = 200, body = RollbackAcceptedView))
))]
async fn rollback<S>(
    _auth: AdminAuth,
    State(state): State<S>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let result = state.admin_services().system().rollback().await?;
    let SystemOperationAccepted::Rollback {
        operation_id,
        message,
        need_restart,
    } = result
    else {
        return Err(CommonError::Internal.into());
    };
    Ok(AdminResponse::new(
        StatusCode::OK,
        RollbackAcceptedView {
            message,
            need_restart,
            operation_id,
        },
    ))
}

const RESTART_PLAN_PATH: &str = "/api/admin/system/restart/check";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = RESTART_PLAN_PATH,
    operation_id = "system_restart_plan",
    responses((status = 200, body = SystemRestartPlan))
))]
async fn restart_plan<S>(
    _auth: AdminAuth,
    State(state): State<S>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let plan = state.admin_services().system().restart_plan().await?;
    Ok(AdminResponse::new(StatusCode::OK, plan))
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RestartRequest {
    confirmation: Option<SystemRestartPlan>,
}

const RESTART_PATH: &str = "/api/admin/system/restart";

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = RESTART_PATH,
    operation_id = "system_restart",
    request_body = ref(Ref::from_schema_name(RestartRequest::name()).ref_location),
    responses((status = 200, body = RestartAcceptedView))
))]
async fn restart<S>(
    _auth: AdminAuth,
    State(state): State<S>,
    payload: Option<AdminJson<RestartRequest>>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let result = state
        .admin_services()
        .system()
        .restart(payload.and_then(|AdminJson(request)| request.confirmation))
        .await?;
    let SystemOperationAccepted::Restart {
        operation_id,
        message,
    } = result
    else {
        return Err(CommonError::Internal.into());
    };
    Ok(AdminResponse::new(
        StatusCode::OK,
        RestartAcceptedView {
            message,
            operation_id,
        },
    ))
}

impl From<(SystemUpdateEvent, crate::time::TimePresenter)> for SystemUpdateEventView {
    fn from((event, time): (SystemUpdateEvent, crate::time::TimePresenter)) -> Self {
        Self {
            id: event.id,
            operation_id: event.operation_id,
            level: update_event_level_name(event.level),
            step: event.step,
            message: event.message,
            terminal: event.terminal,
            progress_percent: event.progress_percent,
            at_display: time.time(&event.occurred_at),
            at: event.occurred_at.to_rfc3339(),
        }
    }
}

fn deployment_mode_label(mode: &str) -> &'static str {
    match mode {
        "docker" => "Docker",
        "cluster" => "集群",
        "binary" => "二进制",
        _ => "源码运行",
    }
}

fn build_type_label(build_type: &str) -> String {
    match build_type {
        "release" => "正式构建",
        "source" => "源码构建",
        "dev" => "开发构建",
        value => value,
    }
    .to_owned()
}

const fn operation_kind_name(kind: SystemOperationKind) -> &'static str {
    match kind {
        SystemOperationKind::Update => "update",
        SystemOperationKind::Rollback => "rollback",
        SystemOperationKind::Restart => "restart",
    }
}

const fn operation_status_name(status: SystemOperationStatus) -> &'static str {
    match status {
        SystemOperationStatus::Idle => "idle",
        SystemOperationStatus::Running => "running",
        SystemOperationStatus::Succeeded => "succeeded",
        SystemOperationStatus::Failed => "failed",
    }
}

const fn update_event_level_name(level: SystemUpdateEventLevel) -> &'static str {
    match level {
        SystemUpdateEventLevel::Info => "info",
        SystemUpdateEventLevel::Warning => "warning",
        SystemUpdateEventLevel::Success => "success",
        SystemUpdateEventLevel::Error => "error",
    }
}
