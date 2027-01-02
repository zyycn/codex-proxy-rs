//! 准备单个插件实例的进程、RPC 会话与能力贡献

use super::restart_circuit::RestartIdentity;
use super::{
    PluginRuntime,
    set::{PreparedContributions, PreparedInstance},
};
use crate::{
    RpcSession, ValidatedPackage,
    callback::{PluginCallbacks, private_state::PluginPrivateState},
};
use gateway_admin::{
    model::{
        AdminError, Revision,
        plugins::{PluginContribution, instances::PluginInstance},
        problem::{PluginError, RuntimeError},
    },
    ports::plugins::PluginStateStoreErrorKind,
};
use gateway_plugin_sdk::{Handshake, Stage, call::registration::Registration};
use std::{sync::Arc, time::Duration};

const PROCESS_PREPARATION_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug)]
pub(super) enum InstancePreparationError {
    UnloadablePackage(crate::PackageError),
    IncompatiblePackage(String),
    Failed(AdminError),
}

impl InstancePreparationError {
    pub(super) fn into_admin_error(self) -> AdminError {
        match self {
            Self::UnloadablePackage(error) => crate::package::inspection_error(error),
            Self::IncompatiblePackage(_) => RuntimeError::IncompatibleVersion.into(),
            Self::Failed(error) => error,
        }
    }
}

impl From<AdminError> for InstancePreparationError {
    fn from(error: AdminError) -> Self {
        Self::Failed(error)
    }
}

impl From<RuntimeError> for InstancePreparationError {
    fn from(error: RuntimeError) -> Self {
        Self::Failed(error.into())
    }
}

pub(super) enum PackageSource {
    Checked(Arc<ValidatedPackage>),
    Archive(Arc<[u8]>),
}

impl PackageSource {
    pub(super) fn read(
        self,
        digest: &str,
        limits: crate::PackageLimits,
    ) -> Result<Arc<ValidatedPackage>, crate::PackageError> {
        match self {
            Self::Checked(package) if package.digest() == digest => Ok(package),
            Self::Checked(_) => Err(crate::PackageError::Digest),
            Self::Archive(archive) => {
                ValidatedPackage::read(archive, Some(digest), limits).map(Arc::new)
            }
        }
    }
}

pub(super) struct Preparation<'a> {
    pub(super) authorization_binding: String,
    pub(super) revision: Revision,
    pub(super) request_body_limit: Option<usize>,
    pub(super) allow_incompatible: bool,
    pub(super) checked: Option<&'a Arc<ValidatedPackage>>,
}

struct StartedInstance {
    plugin_id: String,
    bindings: super::bindings::BindingPlan,
    instance: PluginInstance,
    package: Arc<crate::PreparedPackage>,
    callbacks: Arc<PluginCallbacks>,
    prepared: PreparedInstance,
}

impl PluginRuntime {
    async fn start_instance(
        &self,
        instance: PluginInstance,
        preparation: Preparation<'_>,
        middleware: &mut Option<PluginContribution>,
    ) -> Result<StartedInstance, InstancePreparationError> {
        let Preparation {
            authorization_binding,
            revision,
            request_body_limit,
            allow_incompatible,
            checked,
        } = preparation;
        let validation_slot = self.validation.acquire().await?;
        let source = if let Some(package) = checked {
            PackageSource::Checked(Arc::clone(package))
        } else {
            let mut artifact = self
                .store
                .load_artifact(&instance.artifact_sha256)
                .await
                .map_err(|_| RuntimeError::ArtifactUnavailable)?;
            // 非目标实例恢复失败时仍按已安装制品的订阅范围应用绑定故障策略
            *middleware = artifact.metadata.contributes.remove("middleware");
            PackageSource::Archive(artifact.archive)
        };
        let limits = self.config.package_limits;
        let directory = self.config.cache_directory.clone();
        let host_version = self.config.host_version.clone();
        let schemas = Arc::clone(&self.validation.schemas);
        let (package, validated, instance) = tokio::task::spawn_blocking(move || {
            let _validation_slot = validation_slot;
            let package = source
                .read(&instance.artifact_sha256, limits)
                .map_err(InstancePreparationError::UnloadablePackage)?;
            package
                .manifest()
                .package_for_platform(std::env::consts::OS, std::env::consts::ARCH)
                .map_err(|error| InstancePreparationError::UnloadablePackage(error.into()))?;
            let requirements = crate::package::compatibility_requirements(package.manifest())?;
            if let Some(reason) =
                crate::package::compatibility_warning(&requirements, &host_version)?
            {
                if !allow_incompatible {
                    return Err(InstancePreparationError::IncompatiblePackage(reason));
                }
                tracing::warn!(instance_id = instance.id, reason, "手动尝试启动不兼容插件");
            }
            let manifest = package.manifest();
            let validated = super::configuration::validate(&instance, manifest, &schemas)?;
            let package = Arc::new(package.prepare(&directory).map_err(|error| match error {
                crate::PackageError::Manifest(_) => {
                    InstancePreparationError::UnloadablePackage(error)
                }
                _ => RuntimeError::ArtifactPreparationFailed.into(),
            })?);
            Ok::<_, InstancePreparationError>((package, validated, instance))
        })
        .await
        .map_err(|_| AdminError::internal("插件校验任务失败"))??;
        let super::configuration::ValidatedConfiguration {
            configuration,
            state: state_configuration,
            bindings,
        } = validated;
        let restart_identity = RestartIdentity::new(instance.id.clone(), authorization_binding);
        if self.restart_circuits.is_open(&restart_identity) {
            return Err(RuntimeError::RestartPaused.into());
        }
        let manifest = package.package().manifest().clone();
        let plugin_id = manifest
            .plugin_id()
            .map_err(|_| AdminError::from(PluginError::InvalidId))?;
        let instance_id = instance.id.clone();
        crate::deprecation::report(&manifest, &instance_id)?;
        let owner = self
            .state
            .load_owner(
                gateway_admin::model::plugins::state::PluginStateOwnerRequest {
                    instance_id: instance.id.clone(),
                    artifact_sha256: instance.artifact_sha256.clone(),
                    instance_revision: instance.revision,
                    configuration: state_configuration.clone(),
                },
            )
            .await
            .map_err(|error| match error.kind() {
                PluginStateStoreErrorKind::Unavailable => AdminError::from(error),
                _ => AdminError::from(RuntimeError::StateOwnerRecoveryFailed),
            })?;
        let stateful = !state_configuration.namespaces.is_empty();
        let private_state = Arc::new(PluginPrivateState::new(
            self.state.clone(),
            &manifest,
            state_configuration,
            owner,
        )?);
        let incarnation = uuid::Uuid::new_v4().to_string();
        let lifecycle = self
            .restart_circuits
            .begin(restart_identity)
            .ok_or(RuntimeError::RestartPaused)?;
        let handshake = Handshake {
            protocol_version: gateway_plugin_sdk::PROTOCOL_VERSION,
            artifact_sha256: package.package().digest().into(),
            plugin_id: plugin_id.clone(),
            instance_id: instance_id.clone(),
            generation: revision.get(),
            incarnation,
            configuration,
            contributes: manifest.contributes.clone(),
        };
        let callbacks = Arc::new(PluginCallbacks::new(
            &instance,
            self.config.rpc_limits.maximum_buffered_body_bytes,
            &manifest,
            request_body_limit,
            private_state.clone(),
            self.callbacks.clone(),
        )?);
        let session = match RpcSession::start_supervised(
            package.clone(),
            handshake,
            self.config.rpc_limits,
            &self.processes,
            callbacks.clone(),
            lifecycle,
        )
        .await
        {
            Ok(session) => session,
            Err(crate::RpcError::Budget(gateway_plugin_sdk::CallBudgetError::Invalid {
                stage,
                milliseconds,
            })) => {
                return Err(RuntimeError::InvalidCallBudget {
                    field: crate::package::stage_identifier(&stage)?,
                    milliseconds,
                }
                .into());
            }
            Err(_) => return Err(RuntimeError::HandshakeFailed.into()),
        };
        let maintenance = manifest
            .contributes
            .contains_key(&gateway_plugin_sdk::Capability::Maintenance);
        let session = if self.config.shared_calls && (stateful || maintenance) {
            session.with_barrier(self.state.clone(), instance.revision, stateful)
        } else {
            session
        };
        let prepared = PreparedInstance {
            instance_id: instance_id.clone(),
            artifact_sha256: instance.artifact_sha256.clone(),
            revision: instance.revision,
            session: Arc::new(session),
            private_state: private_state.clone(),
            maintenance,
            provider: None,
            contributions: PreparedContributions::default(),
        };
        Ok(StartedInstance {
            plugin_id,
            bindings,
            instance,
            package,
            callbacks,
            prepared,
        })
    }

    pub(super) async fn prepare_instance(
        &self,
        instance: PluginInstance,
        preparation: Preparation<'_>,
        middleware: &mut Option<PluginContribution>,
    ) -> Result<Arc<PreparedInstance>, InstancePreparationError> {
        // 启动控制期限只包住制品准备与握手，Ready 后每次注册使用协商预算
        let StartedInstance {
            plugin_id,
            bindings,
            instance,
            package,
            callbacks,
            mut prepared,
        } = tokio::time::timeout(
            PROCESS_PREPARATION_TIMEOUT,
            self.start_instance(instance, preparation, middleware),
        )
        .await
        .map_err(|_| RuntimeError::StartupTimeout)??;
        let session = &prepared.session;
        let manifest = package.package().manifest();
        let instance_id = &instance.id;
        let mut commands = Vec::new();
        let mut management = Vec::new();
        let registration = session
            .call(
                gateway_plugin_sdk::call::registration::REGISTER_METHOD,
                session.context(Stage::Registration, session.budget(Stage::Registration)),
                serde_json::json!({}),
                vec![],
            )
            .await
            .map_err(|_| RuntimeError::RegistrationFailed)?;
        let descriptor: Registration = serde_json::from_value(registration.result)
            .map_err(|_| RuntimeError::InvalidRegistration)?;
        if descriptor.contributes != manifest.contributes || !registration.payload.is_empty() {
            return Err(RuntimeError::RegistrationMismatch.into());
        }
        commands.extend(
            crate::adapter::command_line::prepare(
                &instance,
                manifest,
                session.clone(),
                callbacks.clone(),
            )
            .await?,
        );
        if let Some(entry) = crate::adapter::management::prepare(
            &instance,
            package.package(),
            session.clone(),
            callbacks.clone(),
        )
        .await?
        {
            management.push(entry);
        }
        let authentication_entries = crate::adapter::frontend_authentication::prepare_entry(
            bindings.authentication,
            session.clone(),
            callbacks.clone(),
        )
        .await?
        .into_iter()
        .collect();
        let observer_entries = bindings
            .observer
            .map(|compiled| {
                compiled.into_entry(&plugin_id, instance_id, session.clone(), callbacks.clone())
            })
            .into_iter()
            .collect();
        let policy_entries = crate::adapter::policy::compile_entries(
            &plugin_id,
            instance_id,
            bindings.policies,
            session.clone(),
            callbacks.clone(),
        );
        let middleware_entries = crate::adapter::middleware::compile_entries(
            manifest,
            instance_id,
            bindings.middleware,
            session.clone(),
            callbacks.clone(),
        )?;
        prepared.provider =
            crate::adapter::provider::prepare(manifest, plugin_id, &instance, session, &callbacks)
                .await?;
        let upstream_entries = crate::adapter::upstream_adapter::prepare(
            manifest,
            instance_id,
            bindings.upstream,
            Arc::clone(session),
            callbacks,
        )
        .await?;
        let catalog =
            crate::adapter::catalog::prepare(manifest, &instance, session, &upstream_entries)
                .await?;
        prepared.contributions = PreparedContributions {
            observer_entries,
            commands,
            management,
            policy_entries,
            middleware_entries,
            upstream_entries,
            authentication_entries,
            model_aliases: catalog.aliases,
            models: catalog.models,
        };
        Ok(Arc::new(prepared))
    }
}
