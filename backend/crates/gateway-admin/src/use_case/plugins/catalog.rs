//! 按插件选择当前实例，在分页前合并持久化事实与实时诊断

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
};

use super::PluginsService;
use crate::{
    model::{
        AdminError, PageSize, Revision,
        plugins::{
            InstalledPluginArtifact,
            catalog::{
                PluginCatalogItem, PluginCatalogPage, PluginCatalogStatus as Status, PluginDetail,
                PluginViewScope,
            },
            instances::{
                PluginInstance, PluginInstanceRuntimeStatus as Runtime, PluginInstanceView,
            },
            valid_plugin_id,
        },
    },
    use_case::map_store_error,
};

fn check_id(id: &str) -> Result<(), AdminError> {
    if valid_plugin_id(id) {
        Ok(())
    } else {
        Err(AdminError::invalid("插件 ID 不合法"))
    }
}

// 实例按 ID 升序读入，优先启用且修订号较高的配置，相同优先级保留原顺序
fn instance_priority(instance: &PluginInstance) -> Reverse<(bool, Revision)> {
    Reverse((instance.enabled, instance.revision))
}

fn status(current: Option<&PluginInstanceView>, accepted: bool, multiple: bool) -> Status {
    if !accepted {
        return Status::Unaccepted;
    }
    if multiple {
        return Status::Failed;
    }
    let Some(view) = current else {
        return Status::Unconfigured;
    };
    if view
        .runtime
        .failure
        .as_ref()
        .is_some_and(|failure| failure.code == "version_incompatible")
    {
        return Status::Incompatible;
    }
    if view.load_error.is_some() {
        return Status::Failed;
    }
    if view.configuration_required {
        return Status::Unconfigured;
    }
    if !view.instance.enabled {
        return Status::Disabled;
    }
    match view.runtime.status {
        Runtime::Unknown => Status::Unknown,
        Runtime::Blocked | Runtime::PreparationFailed | Runtime::Faulted => Status::Failed,
        Runtime::Running => Status::Enabled,
        _ => Status::Pending,
    }
}

impl PluginsService {
    pub async fn plugin_artifacts(
        &self,
        id: &str,
    ) -> Result<Vec<InstalledPluginArtifact>, AdminError> {
        check_id(id)?;
        self.store
            .query_artifacts(Some(id), None)
            .await
            .map_err(|e| map_store_error(e, "plugin"))
    }

    pub async fn plugin_detail(&self, id: &str) -> Result<Option<PluginDetail>, AdminError> {
        check_id(id)?;
        let mut inventory = self.inventory(PluginViewScope::Detail(id)).await?;
        let Some(group) = inventory.groups.pop() else {
            return Ok(None);
        };
        let mut configurations = self
            .instance_views(
                inventory.snapshot,
                &inventory.artifacts,
                inventory.provider_impacts,
            )
            .await?;
        configurations.sort_by_key(|view| instance_priority(&view.instance));
        let mut artifacts: Vec<_> = inventory.artifacts.into_values().collect();
        artifacts.sort_by_key(|a| Reverse(a.installed_at));
        Ok(Some(PluginDetail {
            version_count: group.version_count,
            has_builtin: group.has_builtin,
            artifacts,
            configurations,
        }))
    }

    pub async fn catalog(
        &self,
        page: u32,
        page_size: PageSize,
        search: &str,
        filter: Option<Status>,
    ) -> Result<PluginCatalogPage, AdminError> {
        if page == 0 {
            return Err(AdminError::invalid("页码须大于零"));
        }
        let mut inventory = self.inventory(PluginViewScope::Catalog).await?;
        let mut diagnostics = self.diagnostics(&inventory.snapshot).await;
        let mut instances: BTreeMap<_, Vec<PluginInstance>> = BTreeMap::new();
        for instance in inventory.snapshot.instances {
            let artifact = inventory
                .artifacts
                .get(&instance.artifact_sha256)
                .ok_or_else(|| AdminError::not_found("插件制品不存在"))?;
            instances
                .entry(artifact.metadata.plugin_id.clone())
                .or_default()
                .push(instance);
        }
        let search = search.trim().to_lowercase();
        let offset = u64::from(page - 1) * u64::from(page_size.get());
        let mut items = Vec::new();
        let mut total = 0;
        for group in inventory.groups {
            let configs = instances
                .remove(group.plugin_id.as_str())
                .unwrap_or_default();
            let mut enabled = configs.iter().filter(|i| i.enabled);
            let mut platforms = BTreeSet::new();
            let multiple = enabled.clone().nth(1).is_some()
                && !enabled.all(|instance| {
                    inventory
                        .artifacts
                        .get(&instance.artifact_sha256)
                        .and_then(|item| item.metadata.provider_id(&instance.configuration))
                        .is_some_and(|id| platforms.insert(id))
                });
            let current = configs.into_iter().min_by_key(instance_priority);
            let digest = current
                .as_ref()
                .map_or(&group.latest_sha256, |i| &i.artifact_sha256);
            let metadata = inventory
                .artifacts
                .remove(digest)
                .ok_or_else(|| AdminError::not_found("插件制品不存在"))?
                .metadata;
            if !search.is_empty()
                && ![
                    &metadata.display_name,
                    &metadata.plugin_id,
                    &metadata.publisher,
                    &metadata.description,
                ]
                .iter()
                .any(|s| s.to_lowercase().contains(&search))
            {
                continue;
            }
            let in_page = total >= offset && items.len() < usize::from(page_size.get());
            // 没有状态筛选时，仅检查本页制品的兼容性和配置
            if !in_page && filter.is_none() {
                total += 1;
                continue;
            }
            let current = match current {
                Some(instance) => Some(
                    self.instance_view(instance, &metadata, &mut diagnostics)
                        .await?,
                ),
                None => None,
            };
            let status = status(current.as_ref(), group.has_accepted, multiple);
            if filter.is_some_and(|value| value != status) {
                continue;
            }
            total += 1;
            if in_page {
                items.push(PluginCatalogItem {
                    metadata,
                    version_count: group.version_count,
                    current,
                    status,
                    multiple_enabled: multiple,
                });
            }
        }
        Ok(PluginCatalogPage {
            items,
            total,
            config_revision: diagnostics.config_revision,
            pending_count: diagnostics.pending_count,
        })
    }
}
