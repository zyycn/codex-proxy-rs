//! 插件实例配置、运行状态、版本切换与回滚的 HTTP 接口

use axum::{
    Router,
    extract::State,
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
};
use gateway_admin::model::plugins::instances::{
    ConfigurePluginInstance, PluginCapabilityBinding, PluginInstance, PluginInstanceMutation,
    PluginInstanceRuntime, PluginInstanceRuntimeFailure, PluginInstanceRuntimeLoad,
    PluginInstanceRuntimeStatus, PluginInstanceView, RollbackPluginInstance,
};
use serde::{Deserialize, Serialize};

use crate::{
    SessionState,
    admin::{AdminAuth, AdminError, AdminJson, AdminQuery, AdminResponse},
};

const LIST_PATH: &str = "/api/admin/plugins/instances";
const CONFIGURE_PATH: &str = "/api/admin/plugins/instances/update";
const ROLLBACK_PATH: &str = "/api/admin/plugins/instances/rollback";
const SWITCH_VERSION_PATH: &str = "/api/admin/plugins/instances/switch-version";
const VERSION_PLAN_PATH: &str = "/api/admin/plugins/instances/version-plan";
const ROLLBACK_PLAN_PATH: &str = "/api/admin/plugins/instances/rollback-plan";
const DISABLE_PATH: &str = "/api/admin/plugins/instances/disable";
const REMOVE_PATH: &str = "/api/admin/plugins/instances/delete";

pub(super) fn router<S: SessionState + Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route(LIST_PATH, get(list::<S>).post(create::<S>))
        .route(CONFIGURE_PATH, post(configure::<S>))
        .route(ROLLBACK_PATH, post(rollback::<S>))
        .route(SWITCH_VERSION_PATH, post(switch_version::<S>))
        .route(VERSION_PLAN_PATH, get(version_plan::<S>))
        .route(ROLLBACK_PLAN_PATH, get(rollback_plan::<S>))
        .route(DISABLE_PATH, post(disable::<S>))
        .route(REMOVE_PATH, post(remove::<S>))
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = PluginInstance))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct InstanceView {
    id: String,
    name: String,
    artifact_sha256: String,
    enabled: bool,
    configuration_required: bool,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    compatibility_warning: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    load_error: Option<String>,
    api_deprecations: Vec<gateway_admin::model::plugins::instances::PluginApiDeprecation>,
    #[cfg_attr(feature = "openapi", schema(value_type = std::collections::BTreeMap<String, serde_json::Value>))]
    configuration: serde_json::Value,
    secret_fields: Vec<String>,
    bindings: Vec<PluginCapabilityBinding>,
    revision: u64,
    running: bool,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    published_revision: Option<u64>,
    runtime: InstanceRuntimeView,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = PluginInstanceRuntimeStatus))]
#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum InstanceRuntimeStatus {
    Disabled,
    Unknown,
    AwaitingPublication,
    Preparing,
    Running,
    Blocked,
    PreparationFailed,
    Faulted,
    Draining,
}

impl From<PluginInstanceRuntimeStatus> for InstanceRuntimeStatus {
    fn from(value: PluginInstanceRuntimeStatus) -> Self {
        match value {
            PluginInstanceRuntimeStatus::Disabled => Self::Disabled,
            PluginInstanceRuntimeStatus::Unknown => Self::Unknown,
            PluginInstanceRuntimeStatus::AwaitingPublication => Self::AwaitingPublication,
            PluginInstanceRuntimeStatus::Preparing => Self::Preparing,
            PluginInstanceRuntimeStatus::Running => Self::Running,
            PluginInstanceRuntimeStatus::Blocked => Self::Blocked,
            PluginInstanceRuntimeStatus::PreparationFailed => Self::PreparationFailed,
            PluginInstanceRuntimeStatus::Faulted => Self::Faulted,
            PluginInstanceRuntimeStatus::Draining => Self::Draining,
        }
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = PluginInstanceRuntimeFailure))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InstanceRuntimeFailure {
    code: String,
    message: String,
}

impl From<PluginInstanceRuntimeFailure> for InstanceRuntimeFailure {
    fn from(value: PluginInstanceRuntimeFailure) -> Self {
        Self {
            code: value.code,
            message: value.message,
        }
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = PluginInstanceRuntime))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct InstanceRuntimeView {
    status: InstanceRuntimeStatus,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    actual_revision: Option<u64>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    actual_artifact_sha256: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    failure: Option<InstanceRuntimeFailure>,
    draining_revisions: Vec<u64>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    load: Option<InstanceRuntimeLoad>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = PluginInstanceRuntimeLoad))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InstanceRuntimeLoad {
    active_calls: usize,
    executing_calls: usize,
    queued_calls: usize,
    resuming_calls: usize,
    pending_callbacks: usize,
    active_streams: usize,
}

impl From<PluginInstanceRuntimeLoad> for InstanceRuntimeLoad {
    fn from(value: PluginInstanceRuntimeLoad) -> Self {
        Self {
            active_calls: value.active_calls,
            executing_calls: value.executing_calls,
            queued_calls: value.queued_calls,
            resuming_calls: value.resuming_calls,
            pending_callbacks: value.pending_callbacks,
            active_streams: value.active_streams,
        }
    }
}

impl From<PluginInstanceRuntime> for InstanceRuntimeView {
    fn from(value: PluginInstanceRuntime) -> Self {
        Self {
            status: value.status.into(),
            actual_revision: value.actual_revision,
            actual_artifact_sha256: value.actual_artifact_sha256,
            failure: value.failure.map(Into::into),
            draining_revisions: value.draining_revisions,
            load: value.load.map(Into::into),
        }
    }
}

impl From<PluginInstanceView> for InstanceView {
    fn from(value: PluginInstanceView) -> Self {
        let PluginInstance {
            id,
            name,
            artifact_sha256,
            enabled,
            trusted_process: _,
            configuration,
            secrets,
            bindings,
            revision,
        } = value.instance;
        Self {
            id,
            name,
            artifact_sha256,
            enabled,
            configuration_required: value.configuration_required,
            compatibility_warning: value.compatibility_warning,
            load_error: value.load_error,
            api_deprecations: value.api_deprecations,
            configuration,
            secret_fields: secrets.into_keys().collect(),
            bindings,
            revision: revision.get(),
            running: value.running,
            published_revision: value.published_revision,
            runtime: value.runtime.into(),
        }
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PluginInstanceMutationResponse {
    id: String,
    config_revision: u64,
}

impl From<PluginInstanceMutation> for PluginInstanceMutationResponse {
    fn from(result: PluginInstanceMutation) -> Self {
        Self {
            id: result.instance.id,
            config_revision: result.config_revision.get(),
        }
    }
}

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = LIST_PATH, operation_id = "get_plugin_instances",
    responses((status = 200, body = Vec<InstanceView>))
))]
async fn list<S: SessionState + Send + Sync>(
    _: AdminAuth,
    State(state): State<S>,
) -> Result<impl IntoResponse, AdminError> {
    let instances: Vec<InstanceView> = state
        .admin_services()
        .plugins()
        .instances()
        .await?
        .into_iter()
        .map(Into::into)
        .collect();
    Ok(AdminResponse::new(StatusCode::OK, instances))
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = LIST_PATH, operation_id = "create_plugin_instance",
    request_body = ConfigurePluginInstance,
    responses((status = 201, body = PluginInstanceMutationResponse))
))]
async fn create<S: SessionState + Send + Sync>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(input): AdminJson<ConfigurePluginInstance>,
) -> Result<impl IntoResponse, AdminError> {
    let result = state
        .admin_services()
        .plugins()
        .configure_instance(None, input, &auth.context().mutation_context())
        .await?;
    Ok(AdminResponse::new(
        StatusCode::CREATED,
        PluginInstanceMutationResponse::from(result),
    ))
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = UpdatePluginInstanceRequest))]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigureRequest {
    id: String,
    instance: ConfigurePluginInstance,
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = CONFIGURE_PATH, operation_id = "update_plugin_instance",
    request_body = ConfigureRequest,
    responses((status = 200, body = PluginInstanceMutationResponse))
))]
async fn configure<S: SessionState + Send + Sync>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<ConfigureRequest>,
) -> Result<impl IntoResponse, AdminError> {
    let result = state
        .admin_services()
        .plugins()
        .configure_instance(
            Some(&request.id),
            request.instance,
            &auth.context().mutation_context(),
        )
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        PluginInstanceMutationResponse::from(result),
    ))
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = DISABLE_PATH, operation_id = "disable_plugin_instance",
    request_body = super::IdRequest,
    responses((status = 200, body = super::PluginMutationResponse))
))]
async fn disable<S: SessionState + Send + Sync>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<super::IdRequest>,
) -> Result<impl IntoResponse, AdminError> {
    let result = state
        .admin_services()
        .plugins()
        .disable_instance(&request.id, &auth.context().mutation_context())
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        super::PluginMutationResponse {
            config_revision: result.config_revision.get(),
        },
    ))
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = PluginVersionChangeRequest))]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RollbackRequest {
    id: String,
    target: RollbackPluginInstance,
}

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = ROLLBACK_PLAN_PATH, operation_id = "get_plugin_rollback_plan",
    params(super::IdRequest),
    responses((status = 200, body = gateway_admin::model::plugins::instances::PluginRollbackPlan))
))]
async fn rollback_plan<S: SessionState + Send + Sync>(
    _: AdminAuth,
    State(state): State<S>,
    AdminQuery(request): AdminQuery<super::IdRequest>,
) -> Result<impl IntoResponse, AdminError> {
    let plan = state
        .admin_services()
        .plugins()
        .rollback_plan(&request.id)
        .await?;
    Ok(AdminResponse::new(StatusCode::OK, plan))
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = ROLLBACK_PATH, operation_id = "rollback_plugin_instance",
    request_body = RollbackRequest,
    responses((status = 200, body = PluginInstanceMutationResponse))
))]
async fn rollback<S: SessionState + Send + Sync>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<RollbackRequest>,
) -> Result<impl IntoResponse, AdminError> {
    let result = state
        .admin_services()
        .plugins()
        .rollback_instance(
            &request.id,
            request.target,
            &auth.context().mutation_context(),
        )
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        PluginInstanceMutationResponse::from(result),
    ))
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = REMOVE_PATH, operation_id = "delete_plugin_instance",
    request_body = super::IdRequest,
    responses((status = 200, body = super::PluginMutationResponse))
))]
async fn remove<S: SessionState + Send + Sync>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<super::IdRequest>,
) -> Result<impl IntoResponse, AdminError> {
    let revision = state
        .admin_services()
        .plugins()
        .delete_instance(&request.id, &auth.context().mutation_context())
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        super::PluginMutationResponse {
            config_revision: revision.get(),
        },
    ))
}

#[cfg_attr(feature = "openapi", derive(utoipa::IntoParams), into_params(parameter_in = Query))]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct VersionPlanQuery {
    id: String,
    artifact_sha256: String,
}

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = VERSION_PLAN_PATH, operation_id = "get_plugin_version_plan",
    params(VersionPlanQuery),
    responses((status = 200, body = gateway_admin::model::plugins::instances::PluginVersionPlan))
))]
async fn version_plan<S: SessionState + Send + Sync>(
    _: AdminAuth,
    State(state): State<S>,
    AdminQuery(request): AdminQuery<VersionPlanQuery>,
) -> Result<impl IntoResponse, AdminError> {
    let plan = state
        .admin_services()
        .plugins()
        .version_plan(&request.id, &request.artifact_sha256)
        .await?;
    Ok(AdminResponse::new(StatusCode::OK, plan))
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = SWITCH_VERSION_PATH, operation_id = "switch_plugin_version",
    request_body = RollbackRequest,
    responses((status = 200, body = PluginInstanceMutationResponse))
))]
async fn switch_version<S: SessionState + Send + Sync>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<RollbackRequest>,
) -> Result<impl IntoResponse, AdminError> {
    let result = state
        .admin_services()
        .plugins()
        .switch_instance_version(
            &request.id,
            request.target,
            &auth.context().mutation_context(),
        )
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        PluginInstanceMutationResponse::from(result),
    ))
}
