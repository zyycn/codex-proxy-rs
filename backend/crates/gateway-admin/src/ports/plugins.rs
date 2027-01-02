//! 插件准备、分发、持久化与私有状态生命周期的外部能力端口

use std::{collections::BTreeMap, sync::Arc};

use async_trait::async_trait;

use super::store::AdminStoreResult;
use crate::model::plugins::distribution::{
    DownloadedPlugin, GithubReleaseQuery, PluginDistributionEgress, PluginRelease,
    PluginSourceBinding, PluginUpdateSource, RemotePluginLocation, SourceCredential,
    SourceCredentialInfo,
};
use crate::model::plugins::instances::{
    PluginInstance, PluginInstanceMutation, PluginInstanceReplacement, PluginInstanceRuntime,
    PluginInstanceSnapshot, PluginVersionConfiguration,
};
use crate::model::plugins::state::{
    ApplyPluginStateMigration, DeletePluginState, PluginStateCommit, PluginStateConfiguration,
    PluginStateMigrationBatch, PluginStateOwner, PluginStateOwnerRequest, PluginStateRecord,
    PluginStateTransition, PluginStateWrite, PutPluginState,
};
use crate::model::{
    AdminError, MutationContext, Revision,
    plugins::{
        InspectedPluginArtifact, InstalledPluginArtifact, PluginArtifactMutation,
        PluginCompatibilityRequirements, PluginSource,
    },
    problem::PluginError,
};
use gateway_core::routing::extensions::ExtensionSetReference;

/// 一次配置变更内复用同一摘要的制品，实例权限、状态及发布资格仍由各阶段独立检查
#[async_trait]
pub trait PluginConfigurationChange: Send + Sync {
    async fn compatibility_warning(
        &mut self,
        archive: Arc<[u8]>,
    ) -> Result<Option<String>, AdminError>;
    async fn validate(
        &mut self,
        instance: PluginInstance,
    ) -> Result<PluginStateConfiguration, AdminError>;
    async fn prepare(
        &self,
        snapshot: PluginInstanceSnapshot,
        confirmation: Option<&crate::model::plugins::instances::PluginCompatibilityConfirmation>,
    ) -> Result<ExtensionSetReference, AdminError>;
}

/// Admin 准备完整候选并保活到提交后的发布结束；进程状态不能代替持久启用状态
#[async_trait]
pub trait PluginPreparation: PluginRuntimeDiagnostics + PluginStateLifecycle {
    /// 静态判断业务配置是否完整，不启动进程；不完整的安装保留为待配置
    async fn configuration_ready(
        &self,
        instance: PluginInstance,
        metadata: &crate::model::plugins::PluginArtifactMetadata,
    ) -> Result<bool, AdminError>;
    fn configuration_change(&self, digest: &str) -> Box<dyn PluginConfigurationChange + '_>;
    async fn validate(
        &self,
        instance: PluginInstance,
    ) -> Result<PluginStateConfiguration, AdminError> {
        self.configuration_change(&instance.artifact_sha256)
            .validate(instance)
            .await
    }
    /// 本次修改的实例 revision 必须等于候选 config_revision，准备失败时拒绝提交；历史故障可隔离
    async fn prepare(
        &self,
        snapshot: PluginInstanceSnapshot,
    ) -> Result<ExtensionSetReference, AdminError>;

    /// 确认由 Admin 校验配置版本，Runtime 复核宿主并仅放行目标实例
    async fn prepare_confirmed(
        &self,
        _snapshot: PluginInstanceSnapshot,
        _confirmation: crate::model::plugins::instances::PluginCompatibilityConfirmation,
    ) -> Result<ExtensionSetReference, AdminError> {
        Err(PluginError::StartupConfirmationUnsupported.into())
    }
}

/// 运行诊断独立于发布准备；没有进程事实时显式返回 None
#[async_trait]
pub trait PluginRuntimeDiagnostics: Send + Sync {
    async fn runtime_diagnostics(
        &self,
        snapshot: &PluginInstanceSnapshot,
        published_revision: Option<u64>,
        published: Option<&ExtensionSetReference>,
    ) -> Option<BTreeMap<String, PluginInstanceRuntime>>;
}

/// 发布实现必须显式承担状态激活、排空和迁移，不能以缺省成功跳过生命周期
#[async_trait]
pub trait PluginStateLifecycle: Send + Sync {
    async fn activate_state(
        &self,
        prepared: &ExtensionSetReference,
        instance: &PluginInstance,
    ) -> Result<(), AdminError>;
    /// 排空指定版本及更早的本地会话，保留正在准备的迁移候选
    async fn quiesce_instance(&self, instance_id: &str, artifact_sha256: &str, revision: Revision);
    async fn migrate_state(
        &self,
        prepared: &ExtensionSetReference,
        transition: PluginStateTransition,
    ) -> Result<(), AdminError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginStateStoreErrorKind {
    Invalid,
    NotFound,
    Conflict,
    Quota,
    PermissionDenied,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("plugin state operation failed")]
pub struct PluginStateStoreError {
    kind: PluginStateStoreErrorKind,
}

impl PluginStateStoreError {
    #[must_use]
    pub const fn new(kind: PluginStateStoreErrorKind) -> Self {
        Self { kind }
    }

    #[must_use]
    pub const fn kind(&self) -> PluginStateStoreErrorKind {
        self.kind
    }
}

impl From<PluginStateStoreError> for AdminError {
    fn from(error: PluginStateStoreError) -> Self {
        let problem = match error.kind() {
            PluginStateStoreErrorKind::Invalid => PluginError::InvalidState,
            PluginStateStoreErrorKind::NotFound => PluginError::StateNotFound,
            PluginStateStoreErrorKind::Conflict => PluginError::StateConflict,
            PluginStateStoreErrorKind::Quota => PluginError::StateQuotaExceeded,
            PluginStateStoreErrorKind::PermissionDenied => PluginError::StateFenceExpired,
            PluginStateStoreErrorKind::Unavailable => PluginError::StateStoreUnavailable,
        };
        Self::from(problem).with_source(error)
    }
}

pub type PluginStateStoreResult<T> = Result<T, PluginStateStoreError>;

/// RPC、流和取消确认期间共享迁移屏障，维护调用还要独占该实例的维护权
#[async_trait]
pub trait PluginCallGuard: Send + Sync {
    /// 对新调用和维护检查当前版本，存量请求只需确认隔离仍生效
    async fn check(&self, require_current: bool) -> PluginStateStoreResult<bool>;
}

/// 私有状态的窄端口；不暴露 SQL、连接或跨命名空间事务
#[async_trait]
pub trait PluginStateStore: Send + Sync {
    async fn enter_call(
        &self,
        _instance_id: &str,
        _artifact_sha256: &str,
        _revision: Revision,
        _maintenance: bool,
    ) -> PluginStateStoreResult<Option<Arc<dyn PluginCallGuard>>> {
        Err(PluginStateStoreError::new(
            PluginStateStoreErrorKind::Unavailable,
        ))
    }

    async fn load_owner(
        &self,
        request: PluginStateOwnerRequest,
    ) -> PluginStateStoreResult<Option<PluginStateOwner>>;
    async fn get(
        &self,
        owner: &PluginStateOwner,
        namespace: &str,
        key: &str,
    ) -> PluginStateStoreResult<Option<PluginStateRecord>>;
    async fn put(
        &self,
        owner: &PluginStateOwner,
        command: PutPluginState,
    ) -> PluginStateStoreResult<PluginStateWrite>;
    async fn delete(
        &self,
        owner: &PluginStateOwner,
        command: DeletePluginState,
    ) -> PluginStateStoreResult<bool>;
    async fn transition_required(
        &self,
        instance_id: &str,
        target: &PluginStateConfiguration,
    ) -> PluginStateStoreResult<bool>;
    async fn begin_transition(
        &self,
        instance_id: &str,
        expected_instance_revision: Revision,
        artifact_sha256: &str,
        target: PluginStateConfiguration,
    ) -> PluginStateStoreResult<PluginStateTransition>;
    async fn migration_batch(
        &self,
        transition_id: &str,
        namespace: &str,
        maximum_records: u32,
    ) -> PluginStateStoreResult<PluginStateMigrationBatch>;
    async fn apply_migration_batch(
        &self,
        command: ApplyPluginStateMigration,
    ) -> PluginStateStoreResult<()>;
    async fn abort_transition(&self, transition_id: &str) -> PluginStateStoreResult<()>;
}

/// Host 拥有联网、重定向、凭据作用域、限流与有界下载，不解释插件包
#[async_trait]
pub trait PluginDistribution: Send + Sync {
    fn validate_source(&self, source: &PluginUpdateSource) -> Result<(), AdminError>;
    fn validate_credential(&self, credential: &SourceCredential) -> Result<(), AdminError>;
    async fn query_release(
        &self,
        query: GithubReleaseQuery,
        credentials: Vec<SourceCredential>,
        egress: Option<PluginDistributionEgress>,
    ) -> Result<PluginRelease, AdminError>;
    async fn download(
        &self,
        location: RemotePluginLocation,
        credentials: Vec<SourceCredential>,
        egress: Option<PluginDistributionEgress>,
    ) -> Result<DownloadedPlugin, AdminError>;
}

/// Runtime 只解释插件包格式；安装事务与来源选择归 Admin
#[async_trait]
pub trait PluginPackageInspector: Send + Sync {
    /// 当前宿主版本、兼容声明与平台的稳定身份，不含敏感信息
    fn compatibility_host_fingerprint(&self) -> Result<String, AdminError> {
        Err(AdminError::internal("宿主兼容声明不可用"))
    }
    /// 完整校验包并返回版本范围诊断；校验失败与可加载但未经宿主承诺的提醒分开
    async fn compatibility_warning(
        &self,
        archive: Arc<[u8]>,
        expected_sha256: String,
    ) -> Result<Option<String>, AdminError> {
        self.inspect(archive, Some(expected_sha256)).await?;
        Ok(None)
    }

    /// 按当前宿主的弃用计划提示旧接口，不改变安装和运行资格
    fn api_deprecations(
        &self,
        _metadata: &crate::model::plugins::PluginArtifactMetadata,
    ) -> Result<Vec<crate::model::plugins::instances::PluginApiDeprecation>, AdminError> {
        Ok(Vec::new())
    }

    async fn inspect(
        &self,
        archive: Arc<[u8]>,
        expected_sha256: Option<String>,
    ) -> Result<InspectedPluginArtifact, AdminError>;

    /// 从已安装且摘要匹配的制品中读取可展示的静态图标，不启动插件实例
    async fn icon(
        &self,
        _archive: Arc<[u8]>,
        _expected_sha256: String,
        _theme: crate::model::plugins::PluginIconTheme,
    ) -> Result<Option<crate::model::plugins::PluginArtifactIconResource>, AdminError> {
        Err(PluginError::IconUnavailable.into())
    }

    /// 只读取已校验包的静态宿主要求；不得准备或启动插件进程
    async fn compatibility(
        &self,
        _archive: Arc<[u8]>,
        _expected_sha256: String,
    ) -> Result<PluginCompatibilityRequirements, AdminError> {
        Err(PluginError::CompatibilityCheckUnavailable.into())
    }
}

#[async_trait]
pub trait PluginStore: Send + Sync {
    /// 启用或更换制品时只查询存量账号使用的认证方式，不加载凭据材料
    async fn provider_authentication_kinds(
        &self,
        _instance_id: &str,
    ) -> AdminStoreResult<Vec<String>> {
        Err(super::store::AdminStoreError::new(
            super::store::AdminStoreErrorKind::Unavailable,
            "plugin provider",
            "plugin provider authentication kinds are unavailable",
        ))
    }

    /// 准备插件平台时只读目录和所属账号，不能从不可用的存储推断目录为空
    async fn provider_snapshot(
        &self,
        _instance_id: &str,
    ) -> AdminStoreResult<crate::model::plugin_provider::ProviderSnapshot> {
        Err(super::store::AdminStoreError::new(
            super::store::AdminStoreErrorKind::Unavailable,
            "plugin provider",
            "plugin provider snapshot is unavailable",
        ))
    }

    /// 只复核精确管理目标的启用、接受事实和版本，不读取实例配置或密钥
    async fn management_target_is_current(
        &self,
        target: &crate::model::plugins::management::PluginManagementTarget,
    ) -> AdminStoreResult<bool>;
    async fn load_instances(&self) -> AdminStoreResult<PluginInstanceSnapshot>;
    /// 在同一快照中读取实例及目录需要的制品，不加载未引用的历史包
    async fn load_plugin_inventory(
        &self,
        scope: crate::model::plugins::catalog::PluginViewScope<'_>,
    ) -> AdminStoreResult<crate::model::plugins::catalog::PluginInventory>;
    /// 读取对应制品最近一次启用时提交的配置，密钥始终留在服务端
    async fn load_version_configuration(
        &self,
        _id: &str,
        _digest: &str,
    ) -> AdminStoreResult<Option<PluginVersionConfiguration>> {
        Ok(None)
    }
    /// 只返回有可恢复配置的制品摘要，不读取敏感值
    async fn configuration_versions(&self, _id: &str) -> AdminStoreResult<Vec<String>> {
        Ok(Vec::new())
    }
    /// 在单个事务中停用确认快照中的实例，保留配置、密钥及私有状态
    async fn disable_instances(
        &self,
        _ids: &[String],
        _expected_revision: Revision,
        _context: &MutationContext,
    ) -> AdminStoreResult<Revision> {
        Err(super::store::AdminStoreError::new(
            super::store::AdminStoreErrorKind::Unavailable,
            "plugin",
            "atomic plugin disable is unavailable",
        ))
    }
    async fn save_instance(
        &self,
        instance: PluginInstance,
        expected_revision: Revision,
        context: &MutationContext,
    ) -> AdminStoreResult<PluginInstanceMutation>;
    async fn save_instance_with_state(
        &self,
        instance: PluginInstance,
        expected_revision: Revision,
        state: PluginStateCommit,
        context: &MutationContext,
    ) -> AdminStoreResult<PluginInstanceMutation> {
        if !state.configuration.namespaces.is_empty() || state.transition_id.is_some() {
            return Err(super::store::AdminStoreError::new(
                super::store::AdminStoreErrorKind::Unavailable,
                "plugin state",
                "plugin state store is unavailable",
            ));
        }
        self.save_instance(instance, expected_revision, context)
            .await
    }
    /// 保存目标并停用明确确认的配置，必须共享事务和配置版本检查
    async fn save_instance_replacing(
        &self,
        instance: PluginInstance,
        expected_revision: Revision,
        state: PluginStateCommit,
        replacements: &[PluginInstanceReplacement],
        context: &MutationContext,
    ) -> AdminStoreResult<PluginInstanceMutation> {
        if !replacements.is_empty() {
            return Err(super::store::AdminStoreError::new(
                super::store::AdminStoreErrorKind::Unavailable,
                "plugin",
                "atomic plugin configuration switching is unavailable",
            ));
        }
        self.save_instance_with_state(instance, expected_revision, state, context)
            .await
    }

    async fn delete_instance(
        &self,
        id: &str,
        expected_revision: Revision,
        context: &MutationContext,
    ) -> AdminStoreResult<Revision>;
    async fn list_update_sources(&self) -> AdminStoreResult<Vec<PluginSourceBinding>>;
    async fn change_update_source(
        &self,
        binding: PluginSourceBinding,
        context: &MutationContext,
    ) -> AdminStoreResult<Revision>;
    async fn list_source_credentials(&self) -> AdminStoreResult<Vec<SourceCredentialInfo>>;
    async fn load_source_credential(&self, id: &str) -> AdminStoreResult<SourceCredential>;
    async fn save_source_credential(
        &self,
        credential: SourceCredential,
        context: &MutationContext,
    ) -> AdminStoreResult<Revision>;
    async fn delete_source_credential(
        &self,
        id: &str,
        context: &MutationContext,
    ) -> AdminStoreResult<Revision>;
    async fn list_artifacts(&self) -> AdminStoreResult<Vec<InstalledPluginArtifact>> {
        self.query_artifacts(None, None).await
    }
    async fn query_artifacts(
        &self,
        plugin_id: Option<&str>,
        digests: Option<&[String]>,
    ) -> AdminStoreResult<Vec<InstalledPluginArtifact>>;
    async fn load_artifact(&self, digest: &str) -> AdminStoreResult<InspectedPluginArtifact>;
    async fn install_artifact(
        &self,
        artifact: InspectedPluginArtifact,
        source: PluginSource,
        context: &MutationContext,
    ) -> AdminStoreResult<PluginArtifactMutation>;
    /// 确认信任并安装精确摘要的制品；安装事实不随实例设置变化
    async fn accept_artifact(
        &self,
        digest: &str,
        context: &MutationContext,
    ) -> AdminStoreResult<PluginArtifactMutation>;
    /// 删除制品及其无引用下载凭据，最后一个版本同时删除来源规则，清理与审计必须原子提交
    async fn delete_artifact(
        &self,
        digest: &str,
        context: &MutationContext,
    ) -> AdminStoreResult<Revision>;
}
