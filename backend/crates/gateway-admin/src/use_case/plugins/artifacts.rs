//! 插件制品的验证、接受、安装与删除，以及首次安装的默认实例配置

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use gateway_core::runtime::SnapshotControl;
use sha2::{Digest as _, Sha256};

use super::super::{map_store_error, publish_committed};
use crate::{
    model::{
        AdminError, MutationContext, Revision,
        plugins::{
            InspectedPluginArtifact, InstalledPluginArtifact, PluginArtifactIconResource,
            PluginArtifactMetadata, PluginArtifactMutation, PluginIconTheme, PluginInstallResult,
            PluginSource,
            distribution::VerifiedPluginArtifact,
            instances::{
                ConfigurePluginInstance, PluginCapabilityBinding, PluginFailurePolicy,
                PluginInstance,
            },
            valid_artifact_sha256,
        },
        problem::PluginError,
    },
    ports::plugins::{
        PluginDistribution, PluginPackageInspector, PluginPreparation, PluginStateStore,
        PluginStore,
    },
    ports::proxy::ProxyStore,
};

use super::state::PluginStateService;

/// 远程插件来源访问所需的传输与受管出站代理目录
pub struct PluginDistributionPorts {
    pub(super) transport: Arc<dyn PluginDistribution>,
    pub(super) proxies: Arc<dyn ProxyStore>,
}

impl PluginDistributionPorts {
    #[must_use]
    pub fn new(transport: Arc<dyn PluginDistribution>, proxies: Arc<dyn ProxyStore>) -> Self {
        Self { transport, proxies }
    }
}

/// 所有安装入口在取得完整包后进入同一校验与事务流程
pub struct PluginsService {
    pub(super) store: Arc<dyn PluginStore>,
    pub(super) inspector: Arc<dyn PluginPackageInspector>,
    pub(super) distribution: PluginDistributionPorts,
    pub(super) snapshots: Arc<dyn SnapshotControl>,
    pub(super) preparation: Arc<dyn PluginPreparation>,
    pub(super) published: gateway_core::runtime::RuntimeSnapshotHandle,
    pub(super) state: PluginStateService,
    pub(super) compatibility: tokio::sync::Mutex<BTreeMap<String, super::instances::PackageStatus>>,
}

impl PluginsService {
    /// 用制品声明推导新建实例的公开配置，不继承已有实例的值或敏感字段
    #[must_use]
    pub fn configuration_defaults(metadata: &PluginArtifactMetadata) -> serde_json::Value {
        configuration_defaults(metadata, &serde_json::Value::Null)
    }

    #[must_use]
    pub fn new(
        store: Arc<dyn PluginStore>,
        inspector: Arc<dyn PluginPackageInspector>,
        distribution: PluginDistributionPorts,
        snapshots: Arc<dyn SnapshotControl>,
        preparation: Arc<dyn PluginPreparation>,
        published: gateway_core::runtime::RuntimeSnapshotHandle,
        state: Arc<dyn PluginStateStore>,
    ) -> Self {
        Self {
            store,
            inspector,
            distribution,
            snapshots,
            preparation,
            published,
            state: PluginStateService::new(state),
            compatibility: tokio::sync::Mutex::new(BTreeMap::new()),
        }
    }

    pub async fn list(&self) -> Result<Vec<InstalledPluginArtifact>, AdminError> {
        self.store
            .list_artifacts()
            .await
            .map_err(|error| map_store_error(error, "plugin"))
    }

    pub async fn icon(
        &self,
        digest: &str,
        theme: PluginIconTheme,
    ) -> Result<PluginArtifactIconResource, AdminError> {
        if !valid_artifact_sha256(digest) {
            return Err(PluginError::InvalidDigest.into());
        }
        let artifact = self
            .store
            .load_artifact(digest)
            .await
            .map_err(|error| map_store_error(error, "plugin"))?;
        if artifact.metadata.icon.is_none() {
            return Err(PluginError::IconNotFound.into());
        }
        self.inspector
            .icon(artifact.archive, digest.to_owned(), theme)
            .await?
            .ok_or_else(|| PluginError::IconNotFound.into())
    }

    pub async fn verify_upload(
        &self,
        archive: Arc<[u8]>,
    ) -> Result<VerifiedPluginArtifact, AdminError> {
        let artifact = self.inspector.inspect(archive, None).await?;
        Ok(VerifiedPluginArtifact {
            metadata: artifact.metadata,
            source: PluginSource::Upload,
        })
    }

    /// 管理上传固定为自定义来源；调用方不能借通用参数声明官方身份
    pub async fn install_upload(
        &self,
        archive: Arc<[u8]>,
        expected_sha256: Option<String>,
        context: &MutationContext,
    ) -> Result<PluginInstallResult, AdminError> {
        if expected_sha256.is_none() {
            return Err(PluginError::VerifiedDigestRequired.into());
        }
        let artifact = self.inspector.inspect(archive, expected_sha256).await?;
        let mutation = self
            .persist(artifact, PluginSource::Upload, context)
            .await?;
        self.complete_install(mutation, context).await
    }

    /// 接受已导入但尚未安装的制品；官方发行导入也必须经过管理员的这一步
    pub async fn accept_artifact(
        &self,
        digest: &str,
        context: &MutationContext,
    ) -> Result<PluginInstallResult, AdminError> {
        if !valid_artifact_sha256(digest) {
            return Err(PluginError::InvalidDigest.into());
        }
        let mutation = self
            .store
            .accept_artifact(digest, context)
            .await
            .map_err(|error| map_store_error(error, "plugin"))?;
        publish_committed(self.snapshots.as_ref(), mutation.config_revision).await?;
        self.finish_install(mutation, context).await
    }

    pub(super) async fn complete_install(
        &self,
        mutation: PluginArtifactMutation,
        context: &MutationContext,
    ) -> Result<PluginInstallResult, AdminError> {
        let digest = mutation.artifact.metadata.sha256.clone();
        self.accept_artifact(&digest, context).await
    }

    async fn finish_install(
        &self,
        mut mutation: PluginArtifactMutation,
        context: &MutationContext,
    ) -> Result<PluginInstallResult, AdminError> {
        let metadata = mutation.artifact.metadata.clone();
        let creation_id = default_instance_id(&metadata.plugin_id);
        // 其它管理员写入或同插件的并发安装可能推进全局 revision；稳定 creation ID
        // 配合每轮重新读取，既不会复制默认实例，也不会覆盖先完成的另一个版本
        for _ in 0..3 {
            let snapshot = self
                .store
                .load_instances()
                .await
                .map_err(|error| map_store_error(error, "plugin"))?;
            if let Some((default_instance_id, required)) = self
                .existing_plugin_instance(&snapshot, &metadata, &creation_id)
                .await?
            {
                mutation.config_revision = snapshot.config_revision;
                return Ok(PluginInstallResult {
                    mutation,
                    default_instance_id,
                    configuration_required: required,
                });
            }

            // 只有首次创建实例才需要推导默认配置，已有实例不会切换到本次接受的版本
            let probe = default_instance(&metadata, &creation_id, snapshot.config_revision);
            let configuration_required = !self
                .preparation
                .configuration_ready(probe.clone(), &metadata)
                .await?;
            let status = self.package_status(&metadata.sha256).await?;
            let compatible = status.warning.is_none() && status.load_error.is_none();
            let input = ConfigurePluginInstance {
                compatibility_confirmation: None,
                replace_instances: Vec::new(),
                creation_id: Some(creation_id.clone()),
                expected_revision: None,
                name: probe.name,
                artifact_sha256: metadata.sha256.clone(),
                enabled: !configuration_required && compatible,
                configuration: probe.configuration,
                secrets: Default::default(),
                bindings: probe.bindings,
            };
            match self.configure_instance(None, input, context).await {
                Ok(configured) => {
                    mutation.config_revision = configured.config_revision;
                    return Ok(PluginInstallResult {
                        mutation,
                        default_instance_id: Some(configured.instance.id),
                        configuration_required,
                    });
                }
                Err(error) if error.kind() == crate::model::AdminErrorKind::Conflict => {}
                Err(error) => return Err(error),
            }
        }
        Err(PluginError::InstallConflict.into())
    }

    async fn existing_plugin_instance(
        &self,
        snapshot: &crate::model::plugins::instances::PluginInstanceSnapshot,
        metadata: &PluginArtifactMetadata,
        default_id: &str,
    ) -> Result<Option<(Option<String>, bool)>, AdminError> {
        let digests: Vec<_> = snapshot
            .instances
            .iter()
            .map(|i| i.artifact_sha256.clone())
            .collect();
        let artifacts = self
            .store
            .query_artifacts(Some(&metadata.plugin_id), Some(&digests))
            .await
            .map_err(|error| map_store_error(error, "plugin"))?;
        let matching_digests = artifacts
            .into_iter()
            .filter(|artifact| artifact.metadata.plugin_id == metadata.plugin_id)
            .map(|artifact| artifact.metadata.sha256)
            .collect::<BTreeSet<_>>();
        let Some(instance) = snapshot
            .instances
            .iter()
            .find(|instance| matching_digests.contains(&instance.artifact_sha256))
        else {
            return Ok(None);
        };
        if instance.id == default_id && instance.artifact_sha256 == metadata.sha256 {
            let required = !self
                .preparation
                .configuration_ready(instance.clone(), metadata)
                .await?;
            Ok(Some((Some(instance.id.clone()), required)))
        } else {
            Ok(Some((None, false)))
        }
    }

    pub(super) async fn persist(
        &self,
        artifact: InspectedPluginArtifact,
        source: PluginSource,
        context: &MutationContext,
    ) -> Result<PluginArtifactMutation, AdminError> {
        let mutation = self
            .store
            .install_artifact(artifact, source, context)
            .await
            .map_err(|error| map_store_error(error, "plugin"))?;
        publish_committed(self.snapshots.as_ref(), mutation.config_revision).await?;
        Ok(mutation)
    }

    pub async fn delete(
        &self,
        digest: &str,
        context: &MutationContext,
    ) -> Result<Revision, AdminError> {
        let revision = self
            .store
            .delete_artifact(digest, context)
            .await
            .map_err(|error| map_store_error(error, "plugin"))?;
        publish_committed(self.snapshots.as_ref(), revision).await?;
        Ok(revision)
    }
}

fn default_instance_id(plugin_id: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(b"codex-proxy-rs/plugin-default-instance/v1\0");
    hash.update(plugin_id.as_bytes());
    let digest = hash.finalize();
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    // RFC 9562 UUIDv8 保留给应用自定义派生；variant 固定为 RFC 4122
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    uuid::Uuid::from_bytes(bytes).to_string()
}

pub(super) fn configuration_defaults(
    metadata: &PluginArtifactMetadata,
    existing: &serde_json::Value,
) -> serde_json::Value {
    let schema = &metadata.configuration_schema;
    let mut configuration = schema
        .get("default")
        .filter(|value| value.is_object())
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    merge_property_defaults(&mut configuration, schema, existing);
    if let Some(configuration) = configuration.as_object_mut() {
        for secret in &metadata.secret_fields {
            configuration.remove(secret);
        }
    }
    configuration
}

fn merge_property_defaults(
    value: &mut serde_json::Value,
    schema: &serde_json::Value,
    existing: &serde_json::Value,
) {
    let (Some(value), Some(properties)) = (
        value.as_object_mut(),
        schema
            .get("properties")
            .and_then(serde_json::Value::as_object),
    ) else {
        return;
    };
    let required = schema
        .get("required")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .collect::<BTreeSet<_>>();
    for (name, property) in properties {
        let previous = &existing[name.as_str()];
        if let Some(current) = value.get_mut(name) {
            merge_property_defaults(current, property, previous);
        } else if let Some(mut default) = property.get("default").cloned() {
            merge_property_defaults(&mut default, property, previous);
            value.insert(name.clone(), default);
        } else if previous.is_object() || required.contains(name.as_str()) {
            // 子字段的默认值不能凭空启用可选对象。已有对象和必填对象仍需补齐嵌套值
            let mut nested = serde_json::json!({});
            merge_property_defaults(&mut nested, property, previous);
            if nested.as_object().is_some_and(|object| !object.is_empty()) {
                value.insert(name.clone(), nested);
            }
        }
    }
}

pub(super) fn default_bindings(metadata: &PluginArtifactMetadata) -> Vec<PluginCapabilityBinding> {
    metadata
        .contributes
        .iter()
        .filter(|(capability, _)| {
            !matches!(
                capability.as_str(),
                "frontend_authentication"
                    | "management"
                    | "command_line"
                    | "model_catalog"
                    | "provider"
                    | "maintenance"
            )
        })
        .flat_map(|(capability, contribution)| {
            contribution.stages.iter().flat_map(move |stage| {
                let events: &[Option<&str>] = if capability == "observer" {
                    &[Some("request_completed"), Some("websocket_response")]
                } else {
                    &[None]
                };
                events.iter().map(move |event| PluginCapabilityBinding {
                    contribution: contribution.id.clone(),
                    stage: stage.clone(),
                    order: 0,
                    failure_policy: if stage == "observation" {
                        PluginFailurePolicy::Observe
                    } else {
                        PluginFailurePolicy::Reject
                    },
                    client_key_ids: Vec::new(),
                    account_group_ids: Vec::new(),
                    provider_ids: Vec::new(),
                    models: Vec::new(),
                    event: event.map(str::to_owned),
                    identity_bindings: Vec::new(),
                })
            })
        })
        .collect()
}

fn default_instance(
    metadata: &PluginArtifactMetadata,
    id: &str,
    revision: Revision,
) -> PluginInstance {
    let display_name = metadata.display_name.trim();
    PluginInstance {
        id: id.to_owned(),
        name: if display_name.len() <= 128 {
            display_name.to_owned()
        } else {
            metadata.plugin_id.clone()
        },
        artifact_sha256: metadata.sha256.clone(),
        enabled: false,
        trusted_process: true,
        configuration: PluginsService::configuration_defaults(metadata),
        secrets: Default::default(),
        bindings: default_bindings(metadata),
        revision,
    }
}
