//! 插件更新来源、下载凭据与远程发行安装的 HTTP 接口

use axum::{
    Router,
    extract::State,
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
};
use gateway_admin::model::plugins::distribution::{
    DownloadPurpose, GithubReleaseQuery, RemotePluginInstall, RemotePluginVerify,
    SourceAuthentication, SourceCredentialInfo,
};
use serde::Deserialize;

use super::artifacts::{InstallResultView, VerifiedArtifactView};
use crate::{
    SessionState,
    admin::{AdminAuth, AdminError, AdminJson, AdminResponse},
};

const UPDATE_SOURCES_PATH: &str = "/api/admin/plugins/update-sources";
const QUERY_PATH: &str = "/api/admin/plugins/releases/query";
const CHECK_UPDATE_PATH: &str = "/api/admin/plugins/updates/check";
const INSTALL_PATH: &str = "/api/admin/plugins/artifacts/install";
const VERIFY_PATH: &str = "/api/admin/plugins/artifacts/verify";
const CREDENTIALS_PATH: &str = "/api/admin/plugins/source-credentials";
const REMOVE_CREDENTIAL_PATH: &str = "/api/admin/plugins/source-credentials/delete";

pub(super) fn router<S: SessionState + Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route(
            UPDATE_SOURCES_PATH,
            get(update_sources::<S>).post(change_update_source::<S>),
        )
        .route(QUERY_PATH, post(query::<S>))
        .route(CHECK_UPDATE_PATH, post(check_update::<S>))
        .route(INSTALL_PATH, post(install::<S>))
        .route(VERIFY_PATH, post(verify::<S>))
        .route(
            CREDENTIALS_PATH,
            get(credentials::<S>).post(create_credential::<S>),
        )
        .route(REMOVE_CREDENTIAL_PATH, post(remove_credential::<S>))
}

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = UPDATE_SOURCES_PATH, operation_id = "get_plugin_update_sources",
    responses((status = 200, body = Vec<gateway_admin::model::plugins::distribution::PluginSourceBinding>))
))]
async fn update_sources<S: SessionState + Send + Sync>(
    _: AdminAuth,
    State(state): State<S>,
) -> Result<impl IntoResponse, AdminError> {
    let sources = state.admin_services().plugins().update_sources().await?;
    Ok(AdminResponse::new(StatusCode::OK, sources))
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = UPDATE_SOURCES_PATH, operation_id = "update_plugin_source",
    request_body = inline(gateway_admin::model::plugins::distribution::PluginSourceBinding),
    responses((status = 200, body = super::PluginMutationResponse))
))]
async fn change_update_source<S: SessionState + Send + Sync>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(binding): AdminJson<gateway_admin::model::plugins::distribution::PluginSourceBinding>,
) -> Result<impl IntoResponse, AdminError> {
    let revision = state
        .admin_services()
        .plugins()
        .change_update_source(binding, &auth.context().mutation_context())
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        super::PluginMutationResponse {
            config_revision: revision.get(),
        },
    ))
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = QueryPluginReleaseRequest))]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ReleaseQueryRequest {
    query: GithubReleaseQuery,
    #[serde(default)]
    credential_ids: Vec<String>,
    #[serde(default)]
    outbound_proxy_id: Option<String>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = PluginUpdateCheckRequest))]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UpdateCheckRequest {
    plugin_id: String,
    #[serde(default)]
    credential_ids: Vec<String>,
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = CHECK_UPDATE_PATH, operation_id = "check_plugin_update",
    request_body = UpdateCheckRequest,
    responses((status = 200, body = gateway_admin::model::plugins::distribution::PluginUpdateCheck))
))]
async fn check_update<S: SessionState + Send + Sync>(
    _: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<UpdateCheckRequest>,
) -> Result<impl IntoResponse, AdminError> {
    let check = state
        .admin_services()
        .plugins()
        .check_update(&request.plugin_id, &request.credential_ids)
        .await?;
    Ok(AdminResponse::new(StatusCode::OK, check))
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = CreatePluginSourceCredentialRequest))]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CredentialRequest {
    name: String,
    origin: String,
    path_prefix: String,
    purposes: Vec<DownloadPurpose>,
    authentication: SourceAuthentication,
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = QUERY_PATH, operation_id = "query_plugin_release",
    request_body = ReleaseQueryRequest,
    responses((status = 200, body = gateway_admin::model::plugins::distribution::PluginRelease))
))]
async fn query<S: SessionState + Send + Sync>(
    _: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<ReleaseQueryRequest>,
) -> Result<impl IntoResponse, AdminError> {
    let release = state
        .admin_services()
        .plugins()
        .query_release(
            request.query,
            &request.credential_ids,
            request.outbound_proxy_id.as_deref(),
        )
        .await?;
    Ok(AdminResponse::new(StatusCode::OK, release))
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = VERIFY_PATH, operation_id = "verify_remote_plugin",
    request_body = RemotePluginVerify,
    responses((status = 200, body = VerifiedArtifactView))
))]
async fn verify<S: SessionState + Send + Sync>(
    _: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<RemotePluginVerify>,
) -> Result<impl IntoResponse, AdminError> {
    let result = state
        .admin_services()
        .plugins()
        .verify_remote(request)
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        VerifiedArtifactView::new(result),
    ))
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = INSTALL_PATH, operation_id = "install_remote_plugin",
    request_body = RemotePluginInstall,
    responses((status = 201, body = InstallResultView))
))]
async fn install<S: SessionState + Send + Sync>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<RemotePluginInstall>,
) -> Result<impl IntoResponse, AdminError> {
    let result = state
        .admin_services()
        .plugins()
        .install_remote(request, &auth.context().mutation_context())
        .await?;
    Ok(AdminResponse::new(
        StatusCode::CREATED,
        InstallResultView::new(result),
    ))
}

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = CREDENTIALS_PATH, operation_id = "get_plugin_source_credentials",
    responses((status = 200, body = Vec<SourceCredentialInfo>))
))]
async fn credentials<S: SessionState + Send + Sync>(
    _: AdminAuth,
    State(state): State<S>,
) -> Result<impl IntoResponse, AdminError> {
    let credentials = state
        .admin_services()
        .plugins()
        .source_credentials()
        .await?;
    Ok(AdminResponse::new(StatusCode::OK, credentials))
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = CREDENTIALS_PATH, operation_id = "create_plugin_source_credential",
    request_body = CredentialRequest,
    responses((status = 201, body = SourceCredentialInfo))
))]
async fn create_credential<S: SessionState + Send + Sync>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<CredentialRequest>,
) -> Result<impl IntoResponse, AdminError> {
    let info = SourceCredentialInfo {
        id: String::new(),
        name: request.name,
        origin: request.origin,
        path_prefix: request.path_prefix,
        purposes: request.purposes,
    };
    let info = state
        .admin_services()
        .plugins()
        .create_source_credential(
            info,
            request.authentication,
            &auth.context().mutation_context(),
        )
        .await?;
    Ok(AdminResponse::new(StatusCode::CREATED, info))
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = REMOVE_CREDENTIAL_PATH, operation_id = "delete_plugin_source_credential",
    request_body = super::IdRequest,
    responses((status = 200, body = super::PluginMutationResponse))
))]
async fn remove_credential<S: SessionState + Send + Sync>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<super::IdRequest>,
) -> Result<impl IntoResponse, AdminError> {
    let revision = state
        .admin_services()
        .plugins()
        .delete_source_credential(&request.id, &auth.context().mutation_context())
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        super::PluginMutationResponse {
            config_revision: revision.get(),
        },
    ))
}
