//! 插件制品列表、图标、上传验证与安装管理的 HTTP 接口

use axum::{
    Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, State, rejection::BytesRejection},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use gateway_admin::model::plugins::{
    InstalledPluginArtifact, PluginArtifactMetadata, PluginIconTheme, PluginInstallResult,
    PluginSource, distribution::VerifiedPluginArtifact,
};
use gateway_admin::model::problem::CommonError;
use serde::{Deserialize, Serialize};

use crate::{
    SessionState,
    admin::{AdminAuth, AdminError, AdminJson, AdminPath, AdminQuery, AdminResponse},
};

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = PluginArtifact))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ArtifactView {
    metadata: PluginArtifactMetadata,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(value_type = std::collections::BTreeMap<String, serde_json::Value>, required = false))]
    configuration_defaults: Option<serde_json::Value>,
    source: PluginSource,
    installed_at: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    accepted_at: Option<String>,
}

impl ArtifactView {
    pub(super) fn new(value: InstalledPluginArtifact) -> Self {
        Self {
            configuration_defaults: value
                .metadata
                .contributes
                .contains_key("provider")
                .then(|| gateway_admin::PluginsService::configuration_defaults(&value.metadata)),
            metadata: value.metadata,
            source: value.source,
            installed_at: value.installed_at.to_rfc3339(),
            accepted_at: value.accepted_at.map(|value| value.to_rfc3339()),
        }
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = VerifiedPluginArtifact))]
#[derive(Serialize)]
pub(super) struct VerifiedArtifactView {
    metadata: PluginArtifactMetadata,
    source: PluginSource,
}

impl VerifiedArtifactView {
    pub(super) fn new(value: VerifiedPluginArtifact) -> Self {
        Self {
            metadata: value.metadata,
            source: value.source,
        }
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = PluginArtifactMutationResponse))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct InstallResultView {
    artifact: ArtifactView,
    config_revision: u64,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    default_instance_id: Option<String>,
    configuration_required: bool,
}

impl InstallResultView {
    pub(super) fn new(value: PluginInstallResult) -> Self {
        Self {
            artifact: ArtifactView::new(value.mutation.artifact),
            config_revision: value.mutation.config_revision.get(),
            default_instance_id: value.default_instance_id,
            configuration_required: value.configuration_required,
        }
    }
}

const UNINSTALL_PATH: &str = "/api/admin/plugins/uninstall";
const LIST_PATH: &str = "/api/admin/plugins/artifacts";
const ICON_PATH: &str = "/api/admin/plugins/artifacts/{sha256}/icon";
const UPLOAD_PATH: &str = "/api/admin/plugins/artifacts/upload";
const VERIFY_UPLOAD_PATH: &str = "/api/admin/plugins/artifacts/upload/verify";
const ACCEPT_PATH: &str = "/api/admin/plugins/artifacts/accept";
const REMOVE_PATH: &str = "/api/admin/plugins/artifacts/delete";

pub(in crate::admin) fn router<S: SessionState + Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route(UNINSTALL_PATH, post(uninstall::<S>))
        .route(LIST_PATH, get(list::<S>))
        .route(ICON_PATH, get(icon::<S>))
        .route(
            UPLOAD_PATH,
            post(upload::<S>).layer(DefaultBodyLimit::max(32 * 1024 * 1024)),
        )
        .route(
            VERIFY_UPLOAD_PATH,
            post(verify_upload::<S>).layer(DefaultBodyLimit::max(32 * 1024 * 1024)),
        )
        .route(ACCEPT_PATH, post(accept::<S>))
        .route(REMOVE_PATH, post(remove::<S>))
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = PluginIconTheme))]
#[derive(Deserialize)]
#[serde(rename_all = "lowercase", deny_unknown_fields)]
enum IconTheme {
    Light,
    Dark,
}

#[cfg_attr(feature = "openapi", derive(utoipa::IntoParams), into_params(parameter_in = Query))]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IconQuery {
    #[cfg_attr(feature = "openapi", param(inline))]
    theme: IconTheme,
}

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = ICON_PATH, operation_id = "get_plugin_artifact_icon",
    params(("sha256" = String, Path), IconQuery),
    responses((status = 200, body = inline(crate::admin::wire::BinaryBody), content_type = "image/*"))
))]
async fn icon<S: SessionState + Send + Sync>(
    _: AdminAuth,
    State(state): State<S>,
    AdminPath(sha256): AdminPath<String>,
    AdminQuery(query): AdminQuery<IconQuery>,
) -> Result<Response, AdminError> {
    let theme = match query.theme {
        IconTheme::Light => PluginIconTheme::Light,
        IconTheme::Dark => PluginIconTheme::Dark,
    };
    let icon = state
        .admin_services()
        .plugins()
        .icon(&sha256, theme)
        .await?;
    let content_type =
        HeaderValue::from_str(&icon.content_type).map_err(|_| CommonError::Internal)?;
    let mut response = Response::new(Body::from(icon.body));
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, content_type);
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        // 图标只作为图片加载；SVG 可用内联样式与内嵌图片，但不能执行脚本或请求外部资源
        HeaderValue::from_static("sandbox; default-src 'none'; style-src 'unsafe-inline'; img-src data:; base-uri 'none'; form-action 'none'"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=31536000, immutable"),
    );
    Ok(response)
}

#[cfg_attr(feature = "openapi", derive(utoipa::IntoParams), into_params(parameter_in = Query))]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ArtifactQuery {
    plugin_id: Option<String>,
}

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = LIST_PATH, operation_id = "get_plugin_artifacts",
    params(ArtifactQuery),
    responses((status = 200, body = Vec<ArtifactView>))
))]
async fn list<S: SessionState + Send + Sync>(
    _: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<ArtifactQuery>,
) -> Result<impl IntoResponse, AdminError> {
    let plugins = state.admin_services().plugins();
    let items: Vec<ArtifactView> = match query.plugin_id {
        Some(id) => plugins.plugin_artifacts(&id).await,
        None => plugins.list().await,
    }?
    .into_iter()
    .map(ArtifactView::new)
    .collect();
    Ok(AdminResponse::new(StatusCode::OK, items))
}

#[cfg_attr(feature = "openapi", derive(utoipa::IntoParams), into_params(parameter_in = Query))]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UploadQuery {
    #[cfg_attr(feature = "openapi", param(required = true, nullable = false))]
    sha256: Option<String>,
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = VERIFY_UPLOAD_PATH, operation_id = "verify_uploaded_plugin",
    request_body(content = inline(crate::admin::wire::BinaryBody), content_type = "application/octet-stream"),
    responses((status = 200, body = VerifiedArtifactView))
))]
async fn verify_upload<S: SessionState + Send + Sync>(
    _: AdminAuth,
    State(state): State<S>,
    bytes: Result<Bytes, BytesRejection>,
) -> Result<impl IntoResponse, AdminError> {
    let bytes = bytes.map_err(super::body_error)?;
    let result = state
        .admin_services()
        .plugins()
        .verify_upload(bytes.to_vec().into())
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        VerifiedArtifactView::new(result),
    ))
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = UPLOAD_PATH, operation_id = "upload_plugin_artifact",
    params(UploadQuery),
    request_body(content = inline(crate::admin::wire::BinaryBody), content_type = "application/octet-stream"),
    responses((status = 201, body = InstallResultView))
))]
async fn upload<S: SessionState + Send + Sync>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<UploadQuery>,
    bytes: Result<Bytes, BytesRejection>,
) -> Result<impl IntoResponse, AdminError> {
    let bytes = bytes.map_err(super::body_error)?;
    let result = state
        .admin_services()
        .plugins()
        .install_upload(
            bytes.to_vec().into(),
            query.sha256,
            &auth.context().mutation_context(),
        )
        .await?;
    Ok(AdminResponse::new(
        StatusCode::CREATED,
        InstallResultView::new(result),
    ))
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = AcceptPluginArtifact))]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AcceptArtifact {
    sha256: String,
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = ACCEPT_PATH, operation_id = "accept_plugin_artifact",
    request_body = AcceptArtifact,
    responses((status = 201, body = InstallResultView))
))]
async fn accept<S: SessionState + Send + Sync>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<AcceptArtifact>,
) -> Result<impl IntoResponse, AdminError> {
    let result = state
        .admin_services()
        .plugins()
        .accept_artifact(&request.sha256, &auth.context().mutation_context())
        .await?;
    Ok(AdminResponse::new(
        StatusCode::CREATED,
        InstallResultView::new(result),
    ))
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = DeletePluginArtifact))]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteArtifact {
    sha256: String,
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = REMOVE_PATH, operation_id = "delete_plugin_artifact",
    request_body = DeleteArtifact,
    responses((status = 204))
))]
async fn remove<S: SessionState + Send + Sync>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<DeleteArtifact>,
) -> Result<impl IntoResponse, AdminError> {
    state
        .admin_services()
        .plugins()
        .delete(&request.sha256, &auth.context().mutation_context())
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = UNINSTALL_PATH, operation_id = "uninstall_plugin",
    request_body = gateway_admin::model::plugins::instances::UninstallPlugin,
    responses((status = 204))
))]
async fn uninstall<S: SessionState + Send + Sync>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<gateway_admin::model::plugins::instances::UninstallPlugin>,
) -> Result<impl IntoResponse, AdminError> {
    state
        .admin_services()
        .plugins()
        .uninstall(request, &auth.context().mutation_context())
        .await?;
    Ok(StatusCode::NO_CONTENT)
}
