//! 一次配置变更内复用目标制品，仅保留不可变包体，不缓存授权或实例校验结果

use std::sync::Arc;

use async_trait::async_trait;
use gateway_admin::{
    model::{
        AdminError,
        plugins::{
            instances::{PluginCompatibilityConfirmation, PluginInstance, PluginInstanceSnapshot},
            state::PluginStateConfiguration,
        },
    },
    ports::plugins::PluginConfigurationChange,
};
use gateway_core::routing::extensions::ExtensionSetReference;
use tokio::sync::OwnedSemaphorePermit;

use super::{PluginRuntime, instance::PackageSource, snapshot::Candidate};
use crate::ValidatedPackage;

pub(super) struct ConfigurationChange<'a> {
    runtime: &'a PluginRuntime,
    digest: String,
    checked: Option<(Arc<ValidatedPackage>, OwnedSemaphorePermit)>,
}

impl<'a> ConfigurationChange<'a> {
    pub(super) fn new(runtime: &'a PluginRuntime, digest: &str) -> Self {
        Self {
            runtime,
            digest: digest.to_owned(),
            checked: None,
        }
    }

    async fn check<T: Send + 'static>(
        &mut self,
        archive: Option<Arc<[u8]>>,
        inspect: impl FnOnce(&ValidatedPackage) -> Result<T, AdminError> + Send + 'static,
    ) -> Result<T, AdminError> {
        let validators = Arc::clone(&self.runtime.validators);
        let slot = if archive.is_some() {
            // 冷检查已持有整个压缩包，与独立检查一样不把包体排队等候校验
            validators
                .try_acquire_owned()
                .map_err(|_| AdminError::unavailable("插件包校验繁忙，请稍后重试"))?
        } else {
            validators
                .acquire_owned()
                .await
                .map_err(|_| AdminError::unavailable("插件校验已停止"))?
        };
        let source = if let Some(archive) = archive {
            PackageSource::Archive(archive)
        } else if let Some((package, _)) = &self.checked {
            PackageSource::Checked(Arc::clone(package))
        } else {
            let artifact = self
                .runtime
                .store
                .load_artifact(&self.digest)
                .await
                .map_err(|_| AdminError::not_found("插件制品不存在"))?;
            PackageSource::Archive(artifact.archive)
        };
        let digest = self.digest.clone();
        let limits = self.runtime.config.package_limits;
        let (package, result) = tokio::task::spawn_blocking(move || {
            let _slot = slot;
            let package = source
                .read(&digest, limits)
                .map_err(crate::package::inspection_error)?;
            let result = inspect(&package)?;
            Ok::<_, AdminError>((package, result))
        })
        .await
        .map_err(|_| AdminError::internal("插件校验任务失败"))??;
        // 等待状态存储或串行准备锁时不占用校验名额，暂存预算满时仍可独立重新校验
        if self.checked.is_none()
            && let Ok(permit) = self.runtime.staged_packages.clone().try_acquire_owned()
        {
            self.checked = Some((package, permit));
        }
        Ok(result)
    }
}

#[async_trait]
impl PluginConfigurationChange for ConfigurationChange<'_> {
    async fn compatibility_warning(
        &mut self,
        archive: Arc<[u8]>,
    ) -> Result<Option<String>, AdminError> {
        let host = self.runtime.config.host_version.clone();
        self.check(Some(archive), move |package| {
            let (_, requirements) = package.inspect()?;
            crate::package::compatibility_warning(&requirements, &host)
        })
        .await
    }

    async fn validate(
        &mut self,
        instance: PluginInstance,
    ) -> Result<PluginStateConfiguration, AdminError> {
        if self.digest != instance.artifact_sha256 {
            return Err(AdminError::invalid("插件配置与制品不匹配"));
        }
        let schemas = Arc::clone(&self.runtime.configuration_schemas);
        self.check(None, move |package| {
            let (_, state) =
                super::configuration::validate(&instance, package.manifest(), &schemas)?;
            Ok(state)
        })
        .await
    }

    async fn prepare(
        &self,
        snapshot: PluginInstanceSnapshot,
        confirmation: Option<&PluginCompatibilityConfirmation>,
    ) -> Result<ExtensionSetReference, AdminError> {
        self.runtime
            .prepare_snapshot(
                snapshot,
                None,
                Some(Candidate {
                    confirmation,
                    checked: self.checked.as_ref().map(|(package, _)| package),
                }),
            )
            .await
    }
}
