//! 插件实例的配置提交、发布、停用与删除用例

use std::collections::{BTreeMap, BTreeSet};

use super::{
    PluginsService,
    configuration::{
        apply_replacements, next_revision, same_creation_request, validate_activation,
        validate_input,
    },
    migration::MigrationTarget,
};
use crate::{
    model::{
        AdminError, MutationContext, Revision,
        plugins::{
            instances::{
                ConfigurePluginInstance, PluginInstance, PluginInstanceMutation,
                PluginInstanceRuntime, PluginInstanceRuntimeStatus, PluginInstanceSnapshot,
                UninstallPlugin,
            },
            state::PluginStateCommit,
        },
    },
    use_case::{map_store_error, publish_committed},
};

impl PluginsService {
    pub async fn configure_instance(
        &self,
        id: Option<&str>,
        input: ConfigurePluginInstance,
        context: &MutationContext,
    ) -> Result<PluginInstanceMutation, AdminError> {
        if id.is_some() && input.creation_id.is_some() {
            return Err(AdminError::invalid("编辑配置不能使用创建标识"));
        }
        if id.is_none() && input.expected_revision.is_some() {
            return Err(AdminError::invalid("创建配置不能指定已有配置版本"));
        }
        if let Some(creation_id) = &input.creation_id {
            let parsed = uuid::Uuid::parse_str(creation_id)
                .map_err(|_| AdminError::invalid("配置创建标识必须是 UUID"))?;
            if parsed.to_string() != *creation_id {
                return Err(AdminError::invalid("配置创建标识必须使用标准 UUID 格式"));
            }
        }
        let snapshot = self
            .store
            .load_instances()
            .await
            .map_err(|e| map_store_error(e, "plugin"))?;
        let existing = match id {
            Some(id) => Some(
                snapshot
                    .instances
                    .iter()
                    .find(|instance| instance.id == id)
                    .cloned()
                    .ok_or_else(|| AdminError::not_found("插件实例不存在"))?,
            ),
            None => input.creation_id.as_ref().and_then(|creation_id| {
                snapshot
                    .instances
                    .iter()
                    .find(|instance| instance.id == *creation_id)
                    .cloned()
            }),
        };
        if let Some(existing) = &existing {
            if id.is_none() && !same_creation_request(existing, &input) {
                return Err(AdminError::conflict("此配置已创建，请加载最新配置后编辑"));
            }
            if input
                .expected_revision
                .is_some_and(|revision| revision != existing.revision.get())
            {
                return Err(AdminError::conflict("插件配置已变更，请加载最新配置后重试"));
            }
        }
        self.configure_from_snapshot(snapshot, existing, input, context)
            .await
    }

    pub(in crate::use_case::plugins) async fn configure_from_snapshot(
        &self,
        mut snapshot: PluginInstanceSnapshot,
        existing: Option<PluginInstance>,
        input: ConfigurePluginInstance,
        context: &MutationContext,
    ) -> Result<PluginInstanceMutation, AdminError> {
        let expected_revision = snapshot.config_revision;
        let candidate_revision = next_revision(expected_revision)?;
        let digests: Vec<_> = snapshot
            .instances
            .iter()
            .map(|i| i.artifact_sha256.clone())
            .chain(std::iter::once(input.artifact_sha256.clone()))
            .collect();
        let artifacts = self
            .store
            .query_artifacts(None, Some(&digests))
            .await
            .map_err(|error| map_store_error(error, "plugin"))?;
        let artifacts: BTreeMap<_, _> = artifacts
            .iter()
            .map(|item| (item.metadata.sha256.as_str(), item))
            .collect();
        let artifact = artifacts
            .get(input.artifact_sha256.as_str())
            .ok_or_else(|| AdminError::not_found("插件制品不存在"))?;
        if artifact.accepted_at.is_none() {
            return Err(AdminError::invalid("请先安装并确认完整信任该版本"));
        }
        let confirmation = input.compatibility_confirmation.as_ref();
        if let Some(confirmed) = confirmation
            && (!input.enabled
                || existing.as_ref().is_none_or(|instance| {
                    instance.id != confirmed.instance_id
                        || instance.revision.get() != confirmed.instance_revision
                })
                || input.artifact_sha256 != confirmed.artifact_sha256
                || self.inspector.compatibility_host_fingerprint()? != confirmed.host_fingerprint)
        {
            return Err(AdminError::conflict(
                "宿主、插件包或配置已变化，请重新确认启动风险",
            ));
        }
        let mut change = self
            .preparation
            .configuration_change(&input.artifact_sha256);
        if input.enabled {
            let status = self
                .check_package(&input.artifact_sha256, Some(change.as_mut()))
                .await?;
            if let Some(reason) = status.load_error {
                return Err(AdminError::invalid(format!(
                    "{reason}，无法启动，请安装兼容版本"
                )));
            }
            if let Some(reason) = status.warning
                && confirmation.is_none()
            {
                return Err(AdminError::conflict(format!(
                    "插件版本不兼容：{reason}；请先确认启动风险"
                )));
            }
        }
        let same_plugin = |digest: &str| {
            artifacts
                .get(digest)
                .is_some_and(|item| item.metadata.plugin_id == artifact.metadata.plugin_id)
        };
        if existing
            .as_ref()
            .is_some_and(|previous| !same_plugin(&previous.artifact_sha256))
        {
            return Err(AdminError::invalid("不能将已有配置切换为另一个插件"));
        }
        if input.enabled {
            validate_activation(
                &input,
                existing.as_ref(),
                &snapshot,
                &artifact.metadata,
                &artifacts,
            )?;
        }
        let saved = if let Some(previous) = &existing
            && previous.artifact_sha256 != input.artifact_sha256
        {
            self.store
                .load_version_configuration(&previous.id, &input.artifact_sha256)
                .await
                .map_err(|error| map_store_error(error, "plugin"))?
        } else {
            None
        };
        let mut secrets = saved.map(|saved| saved.secrets).unwrap_or_else(|| {
            existing
                .as_ref()
                .map_or_else(Default::default, |instance| instance.secrets.clone())
        });
        for (name, value) in input.secrets {
            match value {
                Some(value) => {
                    secrets.insert(name, value);
                }
                None => {
                    secrets.remove(&name);
                }
            }
        }
        let instance = PluginInstance {
            id: existing.as_ref().map_or_else(
                || {
                    input
                        .creation_id
                        .clone()
                        .unwrap_or_else(|| uuid::Uuid::now_v7().to_string())
                },
                |instance| instance.id.clone(),
            ),
            name: input.name.trim().to_owned(),
            artifact_sha256: input.artifact_sha256,
            enabled: input.enabled,
            trusted_process: true,
            configuration: input.configuration,
            secrets,
            bindings: input.bindings,
            revision: candidate_revision,
        };
        validate_input(&instance)?;
        if existing
            .as_ref()
            .is_some_and(|previous| previous.artifact_sha256 != instance.artifact_sha256)
            && !self
                .preparation
                .configuration_ready(instance.clone(), &artifact.metadata)
                .await?
        {
            return Err(AdminError::invalid(
                "目标版本仍缺少必填设置，请补充后再切换",
            ));
        }

        let replacements = input.replace_instances;
        if !replacements.is_empty() {
            if !instance.enabled || replacements.len() > 256 {
                return Err(AdminError::invalid(
                    "仅启用配置时可以切换其他配置，单次最多 256 项",
                ));
            }
            let mut ids = BTreeSet::new();
            for replacement in &replacements {
                if replacement.id == instance.id || !ids.insert(&replacement.id) {
                    return Err(AdminError::invalid("停用列表不能重复或包含当前配置"));
                }
                let previous = snapshot
                    .instances
                    .iter()
                    .find(|item| item.id == replacement.id)
                    .ok_or_else(|| AdminError::conflict("待停用配置已变更，请重新确认"))?;
                if !previous.enabled || previous.revision.get() != replacement.expected_revision {
                    return Err(AdminError::conflict("待停用配置已变更，请重新确认"));
                }
                if !same_plugin(&previous.artifact_sha256) {
                    return Err(AdminError::invalid("只能切换同一插件的配置"));
                }
            }
        }
        let state = change.validate(instance.clone()).await?;
        if let Some(existing) = &existing
            && self.state.transition_required(&existing.id, &state).await?
        {
            return self
                .configure_instance_with_state_transition(
                    snapshot,
                    MigrationTarget {
                        instance,
                        state,
                        change,
                    },
                    &replacements,
                    confirmation,
                    context,
                )
                .await;
        }
        snapshot.instances.retain(|item| item.id != instance.id);
        snapshot.instances.push(instance.clone());
        snapshot.config_revision = candidate_revision;
        apply_replacements(&mut snapshot, &replacements);
        let prepared = change.prepare(snapshot.clone(), confirmation).await?;
        drop(change);
        let result = self
            .store
            .save_instance_replacing(
                instance,
                expected_revision,
                PluginStateCommit {
                    configuration: state,
                    transition_id: None,
                },
                &replacements,
                context,
            )
            .await
            .map_err(|e| map_store_error(e, "plugin"))?;
        self.publish_instance(snapshot, prepared, &result, &replacements, confirmation)
            .await?;
        Ok(result)
    }

    /// 仅操作用户确认过的配置和版本。每步复用已有提交、审计及发布流程。
    pub async fn uninstall(
        &self,
        command: UninstallPlugin,
        context: &MutationContext,
    ) -> Result<(), AdminError> {
        let artifacts = self.plugin_artifacts(&command.plugin_id).await?;
        let confirmed = command.artifacts.iter().collect::<BTreeSet<_>>();
        if confirmed.is_empty()
            || confirmed.len() != command.artifacts.len()
            || artifacts.len() != confirmed.len()
            || artifacts.iter().any(|item| {
                matches!(
                    item.source,
                    crate::model::plugins::PluginSource::Builtin { .. }
                ) || !confirmed.contains(&item.metadata.sha256)
            })
        {
            return Err(uninstall_conflict());
        }
        let detail = self
            .plugin_detail(&command.plugin_id)
            .await?
            .ok_or_else(uninstall_conflict)?;
        let expected = command
            .instances
            .iter()
            .map(|item| (&item.id, item))
            .collect::<BTreeMap<_, _>>();
        if detail.has_builtin
            || expected.len() != command.instances.len()
            || expected.len() != detail.configurations.len()
        {
            return Err(uninstall_conflict());
        }
        // 所有配置通过范围、版本、在途请求检查后，才能停用第一个实例
        for view in &detail.configurations {
            let instance = &view.instance;
            let snapshot = expected.get(&instance.id).ok_or_else(uninstall_conflict)?;
            if instance.revision != snapshot.revision
                || instance.artifact_sha256 != snapshot.artifact_sha256
                || !confirmed.contains(&instance.artifact_sha256)
            {
                return Err(uninstall_conflict());
            }
            if removal_blocked(&view.runtime) {
                return Err(AdminError::conflict(
                    "插件实例仍有请求正在排空，请稍后再卸载",
                ));
            }
        }
        for view in detail.configurations {
            let instance = view.instance;
            let revision = if instance.enabled {
                self.disable_instance_at(&instance.id, Some(instance.revision), context)
                    .await?
                    .instance
                    .revision
            } else {
                instance.revision
            };
            self.delete_instance_at(&instance.id, Some(revision), context)
                .await?;
        }
        for digest in command.artifacts {
            self.delete(&digest, context).await?;
        }
        if !self.plugin_artifacts(&command.plugin_id).await?.is_empty() {
            return Err(uninstall_conflict());
        }
        Ok(())
    }

    pub async fn delete_instance(
        &self,
        id: &str,
        context: &MutationContext,
    ) -> Result<Revision, AdminError> {
        self.delete_instance_at(id, None, context).await
    }

    async fn delete_instance_at(
        &self,
        id: &str,
        expected: Option<Revision>,
        context: &MutationContext,
    ) -> Result<Revision, AdminError> {
        let snapshot = self
            .store
            .load_instances()
            .await
            .map_err(|e| map_store_error(e, "plugin"))?;
        let instance = snapshot
            .instances
            .iter()
            .find(|instance| instance.id == id)
            .ok_or_else(|| AdminError::not_found("插件实例不存在"))?;
        if expected.is_some_and(|revision| instance.revision != revision) {
            return Err(uninstall_conflict());
        }
        if instance.enabled {
            return Err(AdminError::conflict("请先停用插件实例"));
        }
        // 本机正在排空的旧版本可能仍持有实例资源，共享请求租约由删除事务复核
        if self
            .diagnostics(&snapshot)
            .await
            .instances
            .get(id)
            .is_some_and(removal_blocked)
        {
            return Err(AdminError::conflict(
                "插件实例仍有请求正在排空，请稍后再删除",
            ));
        }
        let revision = self
            .store
            .delete_instance(id, snapshot.config_revision, context)
            .await
            .map_err(|e| map_store_error(e, "plugin"))?;
        publish_committed(self.snapshots.as_ref(), revision).await?;
        Ok(revision)
    }

    /// 紧急管理修复不要求损坏插件成功准备；提交后沿用现有发布与暂停合同
    pub async fn disable_instance(
        &self,
        id: &str,
        context: &MutationContext,
    ) -> Result<PluginInstanceMutation, AdminError> {
        self.disable_instance_at(id, None, context).await
    }

    async fn disable_instance_at(
        &self,
        id: &str,
        expected: Option<Revision>,
        context: &MutationContext,
    ) -> Result<PluginInstanceMutation, AdminError> {
        let PluginInstanceSnapshot {
            config_revision,
            instances,
        } = self
            .store
            .load_instances()
            .await
            .map_err(|e| map_store_error(e, "plugin"))?;
        let mut instance = instances
            .into_iter()
            .find(|instance| instance.id == id)
            .ok_or_else(|| AdminError::not_found("插件实例不存在"))?;
        if expected.is_some_and(|revision| instance.revision != revision) {
            return Err(uninstall_conflict());
        }
        instance.enabled = false;
        let result = self
            .store
            .save_instance(instance, config_revision, context)
            .await
            .map_err(|e| map_store_error(e, "plugin"))?;
        publish_committed(self.snapshots.as_ref(), result.config_revision).await?;
        Ok(result)
    }
}

fn uninstall_conflict() -> AdminError {
    AdminError::conflict("插件配置或版本已变化，请刷新后重新确认卸载范围")
}

fn removal_blocked(runtime: &PluginInstanceRuntime) -> bool {
    !runtime.draining_revisions.is_empty()
        || runtime.status == PluginInstanceRuntimeStatus::Draining
        || runtime
            .load
            .as_ref()
            .is_some_and(|load| load.active_calls > 0)
}
