//! 插件实例列表与静态包检查的只读投影，不从发布事实推断进程状态

use std::collections::BTreeMap;

use super::{PackageStatus, PluginsService};
use crate::{
    model::{
        AdminError, AdminErrorKind,
        plugins::{
            catalog::{PluginInventory, PluginRuntimeSnapshot, PluginViewScope},
            instances::{
                PluginInstance, PluginInstanceRuntime, PluginInstanceRuntimeStatus,
                PluginInstanceSnapshot, PluginInstanceView,
            },
        },
    },
    ports::plugins::PluginConfigurationChange,
    use_case::map_store_error,
};

impl PluginsService {
    /// 只校验固定包体，不启动插件；停用实例也需区分兼容性提醒与加载错误
    pub(in crate::use_case::plugins) async fn package_status(
        &self,
        digest: &str,
    ) -> Result<PackageStatus, AdminError> {
        self.check_package(digest, None).await
    }

    pub(super) async fn check_package(
        &self,
        digest: &str,
        change: Option<&mut dyn PluginConfigurationChange>,
    ) -> Result<PackageStatus, AdminError> {
        // 运行宿主和摘要固定，缓存纯静态结论，避免管理页轮询反复解包
        // 只缓存有限数量的确定结果，暂时性错误仍可重试
        if let Some(status) = self.compatibility.lock().await.get(digest).cloned() {
            return Ok(status);
        }
        let artifact = self
            .store
            .load_artifact(digest)
            .await
            .map_err(|error| map_store_error(error, "plugin"))?;
        let warning = if let Some(change) = change {
            change.compatibility_warning(artifact.archive).await
        } else {
            self.inspector
                .compatibility_warning(artifact.archive, digest.to_owned())
                .await
        };
        let status = match warning {
            Ok(warning) => PackageStatus {
                warning,
                load_error: None,
            },
            Err(error) if error.kind() == AdminErrorKind::Invalid => PackageStatus {
                warning: None,
                load_error: Some(error.message().to_owned()),
            },
            Err(error) => return Err(error),
        };
        let mut cache = self.compatibility.lock().await;
        if cache.len() < 128 {
            cache.insert(digest.to_owned(), status.clone());
        }
        Ok(status)
    }

    pub async fn instances(&self) -> Result<Vec<PluginInstanceView>, AdminError> {
        let inventory = self.inventory(PluginViewScope::Instances).await?;
        self.instance_views(
            inventory.snapshot,
            &inventory.artifacts,
            inventory.provider_impacts,
        )
        .await
    }

    pub(in crate::use_case::plugins) async fn inventory(
        &self,
        scope: PluginViewScope<'_>,
    ) -> Result<PluginInventory, AdminError> {
        self.store
            .load_plugin_inventory(scope)
            .await
            .map_err(|e| map_store_error(e, "plugin"))
    }

    pub async fn runtime(&self) -> Result<PluginRuntimeSnapshot, AdminError> {
        let snapshot = self
            .store
            .load_instances()
            .await
            .map_err(|e| map_store_error(e, "plugin"))?;
        Ok(self.diagnostics(&snapshot).await)
    }

    pub(in crate::use_case::plugins) async fn diagnostics(
        &self,
        snapshot: &PluginInstanceSnapshot,
    ) -> PluginRuntimeSnapshot {
        let published = self.published.snapshot_for_diagnostics();
        let published_revision = published.as_ref().map(|snapshot| snapshot.revision().get());
        let mut diagnostics = self
            .preparation
            .runtime_diagnostics(
                snapshot,
                published_revision,
                published
                    .as_ref()
                    .and_then(|snapshot| snapshot.extensions()),
            )
            .await
            .unwrap_or_default();
        let mut pending_count = 0;
        for instance in &snapshot.instances {
            let runtime =
                diagnostics
                    .entry(instance.id.clone())
                    .or_insert_with(|| PluginInstanceRuntime {
                        status: if instance.enabled {
                            PluginInstanceRuntimeStatus::Unknown
                        } else {
                            PluginInstanceRuntimeStatus::Disabled
                        },
                        actual_revision: None,
                        actual_artifact_sha256: None,
                        failure: None,
                        draining_revisions: Vec::new(),
                        load: None,
                    });
            if instance.enabled
                && matches!(
                    runtime.status,
                    PluginInstanceRuntimeStatus::AwaitingPublication
                        | PluginInstanceRuntimeStatus::Preparing
                        | PluginInstanceRuntimeStatus::Draining
                        | PluginInstanceRuntimeStatus::Unknown
                )
            {
                pending_count += 1;
            }
        }
        PluginRuntimeSnapshot {
            pending_count,
            config_revision: snapshot.config_revision.get(),
            published_revision,
            instances: diagnostics,
        }
    }

    pub(in crate::use_case::plugins) async fn instance_views(
        &self,
        snapshot: PluginInstanceSnapshot,
        artifacts: &BTreeMap<String, crate::model::plugins::InstalledPluginArtifact>,
        mut impacts: BTreeMap<String, crate::model::plugins::catalog::ProviderImpact>,
    ) -> Result<Vec<PluginInstanceView>, AdminError> {
        let mut diagnostics = self.diagnostics(&snapshot).await;
        let mut views = Vec::with_capacity(snapshot.instances.len());
        for instance in snapshot.instances {
            let artifact = artifacts
                .get(&instance.artifact_sha256)
                .ok_or_else(|| AdminError::not_found("插件制品不存在"))?;
            let mut view = self
                .instance_view(instance, &artifact.metadata, &mut diagnostics)
                .await?;
            view.provider_impact = impacts.remove(&view.instance.id);
            views.push(view);
        }
        Ok(views)
    }

    pub(in crate::use_case::plugins) async fn instance_view(
        &self,
        instance: PluginInstance,
        metadata: &crate::model::plugins::PluginArtifactMetadata,
        diagnostics: &mut PluginRuntimeSnapshot,
    ) -> Result<PluginInstanceView, AdminError> {
        let runtime = diagnostics
            .instances
            .remove(&instance.id)
            .ok_or_else(|| AdminError::unavailable("插件运行状态不可用"))?;
        let package_status = self.package_status(&instance.artifact_sha256).await?;
        let configuration_required = package_status.load_error.is_none()
            && !self
                .preparation
                .configuration_ready(instance.clone(), metadata)
                .await?;
        Ok(PluginInstanceView {
            provider_impact: None,
            api_deprecations: if package_status.load_error.is_none() {
                self.inspector.api_deprecations(metadata)?
            } else {
                Vec::new()
            },
            configuration_required,
            compatibility_warning: package_status.warning,
            load_error: package_status.load_error,
            running: runtime.status == PluginInstanceRuntimeStatus::Running,
            published_revision: diagnostics.published_revision,
            runtime,
            instance,
        })
    }
}
