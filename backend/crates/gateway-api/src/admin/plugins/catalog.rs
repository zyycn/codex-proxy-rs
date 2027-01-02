//! 插件列表摘要、单插件配置详情与运行状态轮询

use std::collections::BTreeMap;

use axum::{Router, extract::State, http::StatusCode, response::IntoResponse, routing::get};
use gateway_admin::model::plugins::{
    PluginArtifactIcon, PluginContribution,
    catalog::{PluginCatalogItem, PluginCatalogStatus, PluginDetail},
    instances::{PluginApiDeprecation, PluginInstanceView},
};
use serde::{Deserialize, Serialize};

use super::{
    artifacts::ArtifactView,
    instances::{InstanceRuntimeView, InstanceView},
};
use crate::{
    SessionState,
    admin::{AdminAuth, AdminError, AdminPath, AdminQuery, AdminResponse, PageMeta},
};

const LIST_PATH: &str = "/api/admin/plugins/catalog";
const DETAIL_PATH: &str = "/api/admin/plugins/catalog/{plugin_id}";
const RUNTIME_PATH: &str = "/api/admin/plugins/instances/runtime";

pub(super) fn router<S: SessionState + Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route(LIST_PATH, get(list::<S>))
        .route(DETAIL_PATH, get(detail::<S>))
        .route(RUNTIME_PATH, get(runtime::<S>))
}

#[cfg_attr(feature = "openapi", derive(utoipa::IntoParams), into_params(parameter_in = Query))]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CatalogQuery {
    #[cfg_attr(feature = "openapi", param(minimum = 1))]
    page: Option<u32>,
    #[cfg_attr(feature = "openapi", param(minimum = 1, maximum = 200))]
    page_size: Option<u16>,
    search: Option<String>,
    status: Option<PluginCatalogStatus>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = PluginCatalogPage))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CatalogPage {
    items: Vec<CatalogItem>,
    page: PageMeta,
    config_revision: u64,
    pending_count: usize,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = PluginCatalogItem))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CatalogItem {
    plugin_id: String,
    display_name: String,
    publisher: String,
    description: String,
    version: String,
    sha256: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    icon: Option<PluginArtifactIcon>,
    contributes: BTreeMap<String, PluginContribution>,
    version_count: u64,
    status: PluginCatalogStatus,
    multiple_enabled: bool,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    current: Option<CurrentInstance>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = PluginInstanceSummary))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CurrentInstance {
    id: String,
    name: String,
    enabled: bool,
    configuration_required: bool,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    compatibility_warning: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    load_error: Option<String>,
    api_deprecations: Vec<PluginApiDeprecation>,
    runtime: InstanceRuntimeView,
}

impl From<PluginInstanceView> for CurrentInstance {
    fn from(view: PluginInstanceView) -> Self {
        Self {
            id: view.instance.id,
            name: view.instance.name,
            enabled: view.instance.enabled,
            configuration_required: view.configuration_required,
            compatibility_warning: view.compatibility_warning,
            load_error: view.load_error,
            api_deprecations: view.api_deprecations,
            runtime: view.runtime.into(),
        }
    }
}

impl From<PluginCatalogItem> for CatalogItem {
    fn from(item: PluginCatalogItem) -> Self {
        let m = item.metadata;
        Self {
            plugin_id: m.plugin_id,
            display_name: m.display_name,
            publisher: m.publisher,
            description: m.description,
            version: m.version,
            sha256: m.sha256,
            icon: m.icon,
            contributes: m.contributes,
            version_count: item.version_count,
            status: item.status,
            multiple_enabled: item.multiple_enabled,
            current: item.current.map(Into::into),
        }
    }
}

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = LIST_PATH, operation_id = "get_plugin_catalog",
    params(CatalogQuery),
    responses((status = 200, body = CatalogPage))
))]
async fn list<S: SessionState + Send + Sync>(
    _: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<CatalogQuery>,
) -> Result<impl IntoResponse, AdminError> {
    let page = query.page.unwrap_or(1);
    let size = crate::validation::page_size(query.page_size.unwrap_or(20))?;
    let result = state
        .admin_services()
        .plugins()
        .catalog(
            page,
            size,
            query.search.as_deref().unwrap_or_default(),
            query.status,
        )
        .await?;
    let pages = result.total.div_ceil(u64::from(size.get()));
    Ok(AdminResponse::new(
        StatusCode::OK,
        CatalogPage {
            items: result.items.into_iter().map(Into::into).collect(),
            page: PageMeta::new(
                page,
                u32::from(size.get()),
                result.total,
                u32::try_from(pages).unwrap_or(u32::MAX),
            ),
            config_revision: result.config_revision,
            pending_count: result.pending_count,
        },
    ))
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = PluginDetail))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Detail {
    version_count: u64,
    has_builtin: bool,
    artifacts: Vec<ArtifactView>,
    configurations: Vec<InstanceView>,
}

impl From<PluginDetail> for Detail {
    fn from(detail: PluginDetail) -> Self {
        Self {
            version_count: detail.version_count,
            has_builtin: detail.has_builtin,
            artifacts: detail
                .artifacts
                .into_iter()
                .map(ArtifactView::new)
                .collect(),
            configurations: detail.configurations.into_iter().map(Into::into).collect(),
        }
    }
}

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = DETAIL_PATH, operation_id = "get_plugin_detail",
    params(("plugin_id" = String, Path)),
    responses((status = 200, body = Option<Detail>))
))]
async fn detail<S: SessionState + Send + Sync>(
    _: AdminAuth,
    State(state): State<S>,
    AdminPath(id): AdminPath<String>,
) -> Result<impl IntoResponse, AdminError> {
    let result = state.admin_services().plugins().plugin_detail(&id).await?;
    Ok(AdminResponse::new(StatusCode::OK, result.map(Detail::from)))
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = PluginRuntimeSnapshot))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Runtime {
    config_revision: u64,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    published_revision: Option<u64>,
    pending_count: usize,
    instances: BTreeMap<String, InstanceRuntimeView>,
}

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = RUNTIME_PATH, operation_id = "get_plugin_runtime",
    responses((status = 200, body = Runtime))
))]
async fn runtime<S: SessionState + Send + Sync>(
    _: AdminAuth,
    State(state): State<S>,
) -> Result<impl IntoResponse, AdminError> {
    let result = state.admin_services().plugins().runtime().await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        Runtime {
            config_revision: result.config_revision,
            published_revision: result.published_revision,
            pending_count: result.pending_count,
            instances: result
                .instances
                .into_iter()
                .map(|(id, value)| (id, value.into()))
                .collect(),
        },
    ))
}
