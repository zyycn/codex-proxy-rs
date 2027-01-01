//! 在线升级的数据库预检、配置版本复核与重启前插件兼容性检查

use std::{collections::BTreeMap, sync::Arc};

use crate::model::system::{SystemIncompatiblePlugin, SystemRestartPlan};
use crate::ports::system::SystemRestartPreflight;
use async_trait::async_trait;
use sha2::{Digest as _, Sha256};

use crate::{
    model::{AdminErrorKind, Revision},
    ports::{
        plugins::{PluginPackageInspector, PluginStore},
        store::{AdminStoreErrorKind, MigrationReadiness, MigrationStore},
        system::{
            SystemOperationError, SystemOperationErrorKind, SystemUpdateApproval,
            SystemUpdateCandidate, SystemUpdatePreflight,
        },
    },
};

use super::super::plugins::official::{SealedReleaseManifest, validate_update_release};

fn validated_release(
    candidate: &SystemUpdateCandidate,
) -> Result<(semver::Version, SealedReleaseManifest), SystemOperationError> {
    let target = candidate.target_version.trim_start_matches('v');
    let version = semver::Version::parse(target).map_err(|_| invalid("目标网关版本不合法"))?;
    let manifest = validate_update_release(&candidate.release_manifest, target)
        .map_err(|_| invalid("目标发行清单不合法或版本不匹配"))?;
    Ok((version, manifest))
}

/// 在安装前核对发行身份、数据库升级条件和配置版本，重启前单独检查插件合同
pub(crate) struct AdminSystemUpdatePreflight {
    plugins: Arc<dyn PluginStore>,
    migrations: Arc<dyn MigrationStore>,
    inspector: Arc<dyn PluginPackageInspector>,
}

impl AdminSystemUpdatePreflight {
    pub(crate) fn new(
        plugins: Arc<dyn PluginStore>,
        migrations: Arc<dyn MigrationStore>,
        inspector: Arc<dyn PluginPackageInspector>,
    ) -> Self {
        Self {
            plugins,
            migrations,
            inspector,
        }
    }

    async fn config_revision(&self) -> Result<Revision, SystemOperationError> {
        Ok(self
            .plugins
            .load_instances()
            .await
            .map_err(map_store_error)?
            .config_revision)
    }

    async fn release_revision(
        &self,
        candidate: &SystemUpdateCandidate,
    ) -> Result<Revision, SystemOperationError> {
        validated_release(candidate)?;
        self.config_revision().await
    }
}

fn release_digest(candidate: &SystemUpdateCandidate) -> String {
    hex::encode(Sha256::digest(&candidate.release_manifest))
}

#[async_trait]
impl SystemUpdatePreflight for AdminSystemUpdatePreflight {
    async fn validate_update(
        &self,
        candidate: &SystemUpdateCandidate,
        migration_manifest: &[u8],
    ) -> Result<SystemUpdateApproval, SystemOperationError> {
        let config_revision = self.release_revision(candidate).await?;
        let status = self
            .migrations
            .preflight(&release_digest(candidate), migration_manifest)
            .await
            .map_err(|error| {
                let failure = if error.kind() == AdminStoreErrorKind::Invalid {
                    invalid("更新包的数据库迁移清单无效，请更换发行包")
                } else {
                    internal("无法完成数据库升级检查，请检查数据库连接和权限后重试")
                };
                failure.with_source(error)
            })?;
        match status {
            MigrationReadiness::Ready { repairs } => {
                let notice = (!repairs.is_empty()).then(|| {
                    let versions = repairs
                        .iter()
                        .map(|v| format!("{v:04}"))
                        .collect::<Vec<_>>()
                        .join("、");
                    format!("目标版本将在启动时复核并修复迁移 {versions} 所需的数据库结构")
                });
                Ok(SystemUpdateApproval {
                    config_revision,
                    notice,
                })
            }
            MigrationReadiness::HistoryConflict { version } => Err(conflict(format!(
                "数据库迁移 {version:04} 的记录与目标版本不一致，已停止更新，请核对迁移记录和发行版本"
            ))),
            MigrationReadiness::SchemaConflict { version, object } => Err(conflict(format!(
                "数据库对象 {object} 不符合迁移 {version:04} 的结构要求，已停止更新，请核对数据库结构或等待修复版本"
            ))),
        }
    }

    async fn validate_rollback(
        &self,
        candidate: &SystemUpdateCandidate,
    ) -> Result<Revision, SystemOperationError> {
        self.release_revision(candidate).await
    }

    async fn confirm_revision(&self, expected: Revision) -> Result<(), SystemOperationError> {
        let current = self.config_revision().await?;
        if current != expected {
            return Err(conflict("插件配置已变化，请重新执行系统更新"));
        }
        Ok(())
    }
}

fn map_store_error(error: crate::ports::store::AdminStoreError) -> SystemOperationError {
    match error.kind() {
        AdminStoreErrorKind::StaleRevision
        | AdminStoreErrorKind::DuplicateName
        | AdminStoreErrorKind::Conflict => conflict("插件配置已变化，请重新执行系统更新"),
        AdminStoreErrorKind::Invalid | AdminStoreErrorKind::NotFound => {
            conflict("启用插件的制品不完整，无法执行系统更新")
        }
        AdminStoreErrorKind::Unavailable => internal("插件配置暂不可读取"),
    }
}

fn map_inspection_error(error: crate::model::AdminError) -> SystemOperationError {
    match error.kind() {
        AdminErrorKind::Invalid | AdminErrorKind::Conflict | AdminErrorKind::NotFound => {
            conflict("启用插件的制品无法通过兼容性检查")
        }
        _ => internal("插件兼容性检查暂不可用"),
    }
}

fn invalid(message: impl Into<String>) -> SystemOperationError {
    SystemOperationError::new(SystemOperationErrorKind::Invalid, message)
}

fn conflict(message: impl Into<String>) -> SystemOperationError {
    SystemOperationError::new(SystemOperationErrorKind::Conflict, message)
}

fn internal(message: impl Into<String>) -> SystemOperationError {
    SystemOperationError::new(SystemOperationErrorKind::Internal, message)
}

impl AdminSystemUpdatePreflight {
    pub(crate) async fn plan(
        &self,
        candidate: Option<SystemUpdateCandidate>,
    ) -> Result<SystemRestartPlan, SystemOperationError> {
        let snapshot = self
            .plugins
            .load_instances()
            .await
            .map_err(map_store_error)?;
        let mut plan = SystemRestartPlan {
            target_version: candidate.as_ref().map(|item| item.target_version.clone()),
            release_manifest_sha256: candidate.as_ref().map(release_digest),
            config_revision: snapshot.config_revision.get(),
            incompatible_plugins: Vec::new(),
        };
        // 未知目标合同不能证明兼容，列出风险供确认，不改写插件启用配置
        let target = candidate
            .as_ref()
            .map(validated_release)
            .transpose()?
            .map(|(version, manifest)| (version, manifest.into_host_compatibility().ok()));
        let mut inspected: BTreeMap<String, Option<String>> = BTreeMap::new();
        for instance in snapshot.instances.iter().filter(|item| item.enabled) {
            let reason = if let Some(reason) = inspected.get(&instance.artifact_sha256) {
                reason.clone()
            } else {
                let artifact = self
                    .plugins
                    .load_artifact(&instance.artifact_sha256)
                    .await
                    .map_err(map_store_error)?;
                let reason = if let Some((target, host)) = &target {
                    match (
                        host,
                        self.inspector
                            .compatibility(artifact.archive, instance.artifact_sha256.clone())
                            .await,
                    ) {
                        (_, Err(error)) if error.kind() == AdminErrorKind::Invalid => {
                            Some(error.message().to_owned())
                        }
                        (_, Err(error)) => return Err(map_inspection_error(error)),
                        (None, _) => Some("无法确认插件与目标版本兼容".to_owned()),
                        (Some(host), Ok(requirements)) => {
                            let reasons = host.incompatibilities(&requirements, target);
                            (!reasons.is_empty()).then(|| reasons.join("，"))
                        }
                    }
                } else {
                    match self
                        .inspector
                        .compatibility_warning(artifact.archive, instance.artifact_sha256.clone())
                        .await
                    {
                        Ok(warning) => warning,
                        Err(error) if error.kind() == AdminErrorKind::Invalid => {
                            Some(error.message().to_owned())
                        }
                        Err(error) => return Err(map_inspection_error(error)),
                    }
                };
                inspected.insert(instance.artifact_sha256.clone(), reason.clone());
                reason
            };
            if let Some(reason) = reason {
                plan.incompatible_plugins.push(SystemIncompatiblePlugin {
                    instance_id: instance.id.clone(),
                    name: instance.name.clone(),
                    reason,
                });
            }
        }
        plan.incompatible_plugins
            .sort_by(|a, b| a.instance_id.cmp(&b.instance_id));
        Ok(plan)
    }
}

pub(crate) struct ConfirmedPluginRestart {
    pub preflight: Arc<AdminSystemUpdatePreflight>,
    pub confirmation: Option<SystemRestartPlan>,
}

#[async_trait]
impl SystemRestartPreflight for ConfirmedPluginRestart {
    async fn prepare(
        &self,
        candidate: Option<SystemUpdateCandidate>,
    ) -> Result<(), SystemOperationError> {
        let plan = self.preflight.plan(candidate).await?;
        if self
            .confirmation
            .as_ref()
            .is_some_and(|confirmed| confirmed != &plan)
        {
            return Err(conflict("插件配置或目标版本已变化，请重新检查并确认重启"));
        }
        if !plan.incompatible_plugins.is_empty() && self.confirmation.is_none() {
            return Err(conflict("请先确认插件兼容性风险，再重启服务"));
        }
        let revision =
            Revision::new(plan.config_revision).map_err(|_| internal("插件配置版本不合法"))?;
        self.preflight.confirm_revision(revision).await
    }
}
