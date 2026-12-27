//! 准备单个插件实例的进程、RPC 会话与能力贡献

use super::restart_circuit::RestartIdentity;
use super::{
    PluginRuntime,
    set::{PreparedContributions, PreparedInstance},
};
use crate::{
    RpcSession, ValidatedPackage,
    callback::{PluginCallbackPorts, PluginCallbacks, private_state::PluginPrivateState},
};
use gateway_admin::{
    model::{
        AdminError, Revision,
        plugins::{PluginContribution, instances::PluginInstance},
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
            Self::IncompatiblePackage(reason) => {
                AdminError::invalid(format!("插件版本不兼容：{reason}"))
            }
            Self::Failed(error) => error,
        }
    }
}

impl From<AdminError> for InstancePreparationError {
    fn from(error: AdminError) -> Self {
        Self::Failed(error)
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
        let validation_slot = self
            .validators
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| AdminError::unavailable("插件校验已停止"))?;
        let source = if let Some(package) = checked {
            PackageSource::Checked(Arc::clone(package))
        } else {
            let mut artifact = self
                .store
                .load_artifact(&instance.artifact_sha256)
                .await
                .map_err(|_| AdminError::unavailable("插件制品不可用"))?;
            // 非目标实例恢复失败时仍按已安装制品的订阅范围应用绑定故障策略
            *middleware = artifact.metadata.contributes.remove("middleware");
            PackageSource::Archive(artifact.archive)
        };
        let limits = self.config.package_limits;
        let directory = self.config.cache_directory.clone();
        let host_version = self.config.host_version.clone();
        let schemas = Arc::clone(&self.configuration_schemas);
        let (package, configuration, instance, state_configuration) =
            tokio::task::spawn_blocking(move || {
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
                let (configuration, state_configuration) =
                    super::configuration::validate(&instance, manifest, &schemas)?;
                let package =
                    Arc::new(package.prepare(&directory).map_err(|error| match error {
                        crate::PackageError::Manifest(_) => {
                            InstancePreparationError::UnloadablePackage(error)
                        }
                        _ => AdminError::unavailable("插件制品准备失败").into(),
                    })?);
                Ok::<_, InstancePreparationError>((
                    package,
                    configuration,
                    instance,
                    state_configuration,
                ))
            })
            .await
            .map_err(|_| AdminError::internal("插件校验任务失败"))??;
        if self.restart_circuit_is_open(&RestartIdentity::new(
            instance.id.clone(),
            authorization_binding.clone(),
        )) {
            return Err(AdminError::unavailable(
                "插件实例连续异常退出，已暂停自动重启；请检查配置后重新启用",
            )
            .into());
        }
        let manifest = package.package().manifest().clone();
        let plugin_id = manifest
            .plugin_id()
            .map_err(|_| AdminError::invalid("插件身份无效"))?;
        let instance_id = instance.id.clone();
        crate::deprecation::report(&manifest, &instance_id)?;
        let restart_identity =
            RestartIdentity::new(instance_id.clone(), authorization_binding.clone());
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
                PluginStateStoreErrorKind::Unavailable => {
                    AdminError::unavailable("插件状态存储暂不可用")
                }
                _ => AdminError::invalid("插件状态 owner 无法恢复"),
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
            .ok_or_else(|| {
                AdminError::unavailable(
                    "插件实例连续异常退出，已暂停自动重启；请检查配置后重新启用",
                )
            })?;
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
        let mut callbacks = PluginCallbacks::new(
            &instance,
            self.config.rpc_limits.maximum_buffered_body_bytes,
            &manifest,
            self.log_slots.clone(),
            private_state.clone(),
            PluginCallbackPorts {
                services: self.service_ports.clone(),
                usage: self.usage_ports.clone(),
                http: self.http.clone(),
                accounts: self.account_ports.clone(),
                proxies: self.proxy_ports.clone(),
                keys: self.client_key_ports.clone(),
                clients: self.client_identity_port.clone(),
                models: self.model_ports.clone(),
                affinity: self.affinity_ports.clone(),
                resources: self.resource_ports.clone(),
            },
            self.request_limits.clone(),
        )?;
        callbacks.registration_body_limit = request_body_limit;
        let callbacks = Arc::new(callbacks);
        let session = RpcSession::start_supervised(
            package.clone(),
            handshake,
            self.config.rpc_limits,
            &self.processes,
            callbacks.clone(),
            lifecycle,
        )
        .await
        .map_err(|error| match error {
            crate::RpcError::Budget(gateway_plugin_sdk::CallBudgetError::Invalid {
                stage,
                milliseconds,
            }) => AdminError::invalid(format!(
                "插件阶段 {stage:?} 的调用预算无效：{milliseconds} 毫秒"
            )),
            _ => AdminError::unavailable("插件进程握手失败"),
        })?;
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
            contributions: PreparedContributions::default(),
        };
        Ok(StartedInstance {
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
            instance,
            package,
            callbacks,
            mut prepared,
        } = tokio::time::timeout(
            PROCESS_PREPARATION_TIMEOUT,
            self.start_instance(instance, preparation, middleware),
        )
        .await
        .map_err(|_| AdminError::unavailable("插件启动超时"))??;
        let session = &prepared.session;
        let manifest = package.package().manifest();
        let plugin_id = manifest
            .plugin_id()
            .map_err(|_| AdminError::invalid("插件身份无效"))?;
        let instance_id = &instance.id;
        let bindings = &instance.bindings;
        let mut observer_entries = Vec::new();
        let mut commands = Vec::new();
        let mut management = Vec::new();
        let mut policy_entries = Vec::new();
        let mut authentication_entries = Vec::new();
        let registration = session
            .call(
                "plugin.register",
                session.context(Stage::Registration, session.budget(Stage::Registration)),
                serde_json::json!({}),
                vec![],
            )
            .await
            .map_err(|_| AdminError::invalid("插件注册失败"))?;
        let descriptor: Registration = serde_json::from_value(registration.result)
            .map_err(|_| AdminError::invalid("插件注册结果无效"))?;
        if descriptor.contributes != manifest.contributes || !registration.payload.is_empty() {
            return Err(AdminError::invalid("插件注册结果与清单不符").into());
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
        if let Some(entry) = crate::adapter::frontend_authentication::prepare_entry(
            manifest,
            bindings,
            session.clone(),
            callbacks.clone(),
        )
        .await?
        {
            authentication_entries.push(entry);
        }
        if let Some(entry) = crate::adapter::observer::compile_entry(
            manifest,
            &plugin_id,
            instance_id,
            bindings,
            session.clone(),
            callbacks.clone(),
        )? {
            observer_entries.push(entry);
        }
        policy_entries.extend(crate::adapter::policy::compile_entries(
            manifest,
            instance_id,
            bindings,
            session.clone(),
            callbacks.clone(),
        )?);
        let middleware_entries = crate::adapter::middleware::compile_entries(
            manifest,
            instance_id,
            bindings,
            session.clone(),
            callbacks.clone(),
        )?;
        let upstream_entries = crate::adapter::upstream_adapter::prepare(
            manifest,
            &instance,
            Arc::clone(session),
            Arc::clone(&callbacks),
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
