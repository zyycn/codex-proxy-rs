//! 插件列表摘要、单插件配置详情与运行状态轮询

use std::collections::BTreeMap;

use axum::{
    Router,
    extract::{Path, State},
    http::StatusCode,
    response::IntoResponse,
    routing::get,
};
use gateway_admin::model::{
    PageSize,
    plugins::{
        PluginArtifactIcon, PluginContribution,
        catalog::{PluginCatalogItem, PluginCatalogStatus, PluginDetail},
        instances::{PluginApiDeprecation, PluginInstanceView},
    },
};
use serde::{Deserialize, Serialize};

use super::{
    artifacts::ArtifactView,
    instances::{InstanceRuntimeView, InstanceView},
};
use crate::{
    SessionState,
    admin::{
        AdminAuth, AdminEnvelope, AdminError, AdminQuery, AdminResponse, PageMeta,
        wire::map_admin_service_error,
    },
};

pub(super) fn router<S: SessionState + Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route("/api/admin/plugins/catalog", get(list::<S>))
        .route("/api/admin/plugins/catalog/{plugin_id}", get(detail::<S>))
        .route("/api/admin/plugins/instances/runtime", get(runtime::<S>))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CatalogQuery {
    page: Option<u32>,
    page_size: Option<u16>,
    search: Option<String>,
    status: Option<PluginCatalogStatus>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CatalogPage {
    items: Vec<CatalogItem>,
    page: PageMeta,
    config_revision: u64,
    pending_count: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CatalogItem {
    plugin_id: String,
    display_name: String,
    publisher: String,
    description: String,
    version: String,
    sha256: String,
    icon: Option<PluginArtifactIcon>,
    contributes: BTreeMap<String, PluginContribution>,
    version_count: u64,
    status: PluginCatalogStatus,
    multiple_enabled: bool,
    current: Option<CurrentInstance>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CurrentInstance {
    id: String,
    name: String,
    enabled: bool,
    configuration_required: bool,
    compatibility_warning: Option<String>,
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

async fn list<S: SessionState + Send + Sync>(
    _: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<CatalogQuery>,
) -> Result<impl IntoResponse, AdminError> {
    let page = query.page.unwrap_or(1);
    let size = PageSize::new(query.page_size.unwrap_or(20))
        .map_err(|_| AdminError::bad_request("分页大小不合法"))?;
    let result = state
        .admin_services()
        .plugins()
        .catalog(
            page,
            size,
            query.search.as_deref().unwrap_or_default(),
            query.status,
        )
        .await
        .map_err(map_admin_service_error)?;
    let pages = result.total.div_ceil(u64::from(size.get()));
    Ok(AdminResponse::new(
        StatusCode::OK,
        AdminEnvelope::ok(CatalogPage {
            items: result.items.into_iter().map(Into::into).collect(),
            page: PageMeta::new(
                page,
                u32::from(size.get()),
                result.total,
                u32::try_from(pages).unwrap_or(u32::MAX),
            ),
            config_revision: result.config_revision,
            pending_count: result.pending_count,
        }),
    ))
}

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

async fn detail<S: SessionState + Send + Sync>(
    _: AdminAuth,
    State(state): State<S>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, AdminError> {
    let result = state
        .admin_services()
        .plugins()
        .plugin_detail(&id)
        .await
        .map_err(map_admin_service_error)?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        AdminEnvelope::ok(result.map(Detail::from)),
    ))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Runtime {
    config_revision: u64,
    published_revision: Option<u64>,
    pending_count: usize,
    instances: BTreeMap<String, InstanceRuntimeView>,
}

async fn runtime<S: SessionState + Send + Sync>(
    _: AdminAuth,
    State(state): State<S>,
) -> Result<impl IntoResponse, AdminError> {
    let result = state
        .admin_services()
        .plugins()
        .runtime()
        .await
        .map_err(map_admin_service_error)?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        AdminEnvelope::ok(Runtime {
            config_revision: result.config_revision,
            published_revision: result.published_revision,
            pending_count: result.pending_count,
            instances: result
                .instances
                .into_iter()
                .map(|(id, value)| (id, value.into()))
                .collect(),
        }),
    ))
}
