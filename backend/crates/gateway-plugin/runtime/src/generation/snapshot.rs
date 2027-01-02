//! 校验实例配置并准备可发布的完整能力集合

use super::{
    PluginRuntime,
    diagnostics::{PreparationDiagnostic, runtime_failure_from_admin},
    instance::InstancePreparationError,
    set::{PreparedContributions, PreparedSet, fingerprint, instance_fingerprint},
};
use crate::ValidatedPackage;
use async_trait::async_trait;
use futures::{StreamExt as _, TryStreamExt as _, future::BoxFuture};
use gateway_admin::{
    model::{
        AdminError,
        plugins::instances::{
            PluginCompatibilityConfirmation, PluginInstance, PluginInstanceRuntimeFailure,
            PluginInstanceSnapshot,
        },
        problem::RuntimeError,
    },
    ports::plugins::{PluginConfigurationChange, PluginPreparation},
};
use gateway_core::{
    routing::ConfigRevision,
    routing::extensions::{
        ExtensionPreparationError, ExtensionPreparationPort, ExtensionSetId, ExtensionSetReference,
    },
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Weak},
};

/// 仅提交前的候选需要强制本次修改的实例成功，恢复已发布快照时允许隔离故障实例
#[derive(Default)]
pub(super) struct Candidate<'a> {
    pub(super) confirmation: Option<&'a PluginCompatibilityConfirmation>,
    pub(super) checked: Option<&'a Arc<ValidatedPackage>>,
}

const MAXIMUM_INSTANCES: usize = 64;

impl PluginRuntime {
    async fn freeze_provider(
        &self,
        instance: &super::set::PreparedInstance,
        check_authentication: bool,
    ) -> Result<
        Option<(
            gateway_core::routing::ContributedProvider,
            crate::adapter::provider::PluginProvider,
        )>,
        AdminError,
    > {
        let Some(entry) = &instance.provider else {
            return Ok(None);
        };
        let capacity = self
            .provider_capacity
            .as_ref()
            .ok_or(RuntimeError::SchedulerUnavailable)?;
        let snapshot = self
            .store
            .provider_snapshot(&instance.instance_id)
            .await
            .map_err(|_| RuntimeError::CatalogUnavailable)?;
        if check_authentication && !snapshot.account_ids.is_empty() {
            let kinds = self
                .store
                .provider_authentication_kinds(&instance.instance_id)
                .await
                .map_err(|_| RuntimeError::AccountAuthUnavailable)?;
            entry.check_authentication(&kinds)?;
        }
        entry
            .freeze(
                snapshot,
                capacity.leases.clone(),
                capacity.queue.clone(),
                capacity.affinity.clone(),
                capacity.cooldowns.clone(),
                capacity.outbound.clone(),
            )
            .map(Some)
    }

    pub(super) async fn prepare_snapshot(
        &self,
        snapshot: PluginInstanceSnapshot,
        request_body_limit: Option<usize>,
        candidate: Option<Candidate<'_>>,
    ) -> Result<ExtensionSetReference, AdminError> {
        let target_revision = snapshot.config_revision.get();
        self.record_preparation(target_revision, PreparationDiagnostic::Preparing);
        let result = tokio::select! {
            biased;
            () = self.generations.shutting_down.cancelled() => Err(RuntimeError::ShuttingDown.into()),
            result = self.prepare_inner(snapshot, request_body_limit, candidate) => result,
        };
        match &result {
            Ok(reference) => self.record_preparation(
                target_revision,
                PreparationDiagnostic::Prepared {
                    set_id: reference.id().as_str().to_owned(),
                },
            ),
            Err(error) => self.record_preparation(
                target_revision,
                PreparationDiagnostic::Failed(runtime_failure_from_admin(error)),
            ),
        }
        result
    }

    async fn prepare_inner(
        &self,
        snapshot: PluginInstanceSnapshot,
        request_body_limit: Option<usize>,
        candidate: Option<Candidate<'_>>,
    ) -> Result<ExtensionSetReference, AdminError> {
        if self.generations.shutting_down.is_cancelled() {
            return Err(RuntimeError::ShuttingDown.into());
        }
        if snapshot.instances.len() > MAXIMUM_INSTANCES {
            return Err(RuntimeError::InstanceLimit {
                limit: MAXIMUM_INSTANCES,
            }
            .into());
        }
        let required_revision = candidate.as_ref().map(|_| snapshot.config_revision);
        let Candidate {
            confirmation,
            checked,
        } = candidate.unwrap_or_default();
        if let Some(confirmation) = confirmation
            && (confirmation.host_fingerprint
                != crate::package::compatibility_host_fingerprint(&self.config.host_version)?
                || !snapshot.instances.iter().any(|instance| {
                    instance.enabled
                        && instance.id == confirmation.instance_id
                        && instance.artifact_sha256 == confirmation.artifact_sha256
                }))
        {
            return Err(RuntimeError::ConfirmationExpired.into());
        }
        let fingerprint = fingerprint(&snapshot)?;
        let mut index = self.generations.begin_preparation().await?;
        let existing = self.generations.reusable(&fingerprint).await.filter(|set| {
            confirmation.is_none_or(|confirmed| !set.failures.contains_key(&confirmed.instance_id))
        });
        if let Some(set) = existing {
            if snapshot.instances.iter().any(|instance| {
                required_revision == Some(instance.revision)
                    && set.failures.contains_key(&instance.id)
            }) {
                return Err(RuntimeError::StartupFailed.into());
            }
            return Ok(ExtensionSetReference::new(set.id.clone(), set));
        }
        index.retain(|_, instance| instance.strong_count() > 0);
        let mut contributions = PreparedContributions::default();
        let mut sessions = Vec::new();
        let mut providers = Vec::new();
        let mut endpoints = Vec::new();
        let mut executors = Vec::<Arc<dyn gateway_core::engine::provider::Provider>>::new();
        let mut failures = BTreeMap::new();
        let mut identities = BTreeSet::new();
        let mut instances = Vec::new();
        for instance in snapshot
            .instances
            .into_iter()
            .filter(|instance| instance.enabled)
        {
            if !identities.insert(instance.id.clone()) {
                return Err(RuntimeError::DuplicateInstanceId.into());
            }
            let identity = instance_fingerprint(&instance)?;
            instances.push((instance, identity));
        }
        let reusable_instances = &*index;
        // 先完成的实例立即让出并发名额，同名别名等能力仍按快照顺序组合
        let prepared = futures::stream::iter(instances.into_iter().enumerate().map(
            |(index, (instance, identity))| async move {
                let confirmed = confirmation.is_some_and(|item| item.instance_id == instance.id);
                let reusable = reusable_instances
                    .get(&identity)
                    .and_then(Weak::upgrade)
                    .filter(|instance| instance.session.is_ready());
                // 新进程按已存账号复核认证方式，复用实例刷新目录时沿用已核验的声明
                let starting = reusable.is_none();
                let mut middleware = None;
                let result = if let Some(instance) = reusable {
                    Ok(instance)
                } else {
                    self.prepare_instance(
                        instance.clone(),
                        super::instance::Preparation {
                            authorization_binding: identity.clone(),
                            revision: snapshot.config_revision,
                            request_body_limit,
                            allow_incompatible: confirmed,
                            checked: checked.filter(|package| {
                                required_revision == Some(instance.revision)
                                    && instance.artifact_sha256 == package.digest()
                            }),
                        },
                        &mut middleware,
                    )
                    .await
                };
                // 冻结可变目录与账号的失败只影响所属实例，恢复时沿用现有隔离语义
                let required = required_revision == Some(instance.revision) || confirmed;
                let result = match result {
                    Ok(prepared) => self
                        .freeze_provider(&prepared, required || starting)
                        .await
                        .map(|provider| (prepared, provider))
                        .map_err(InstancePreparationError::Failed),
                    Err(error) => Err(error),
                };
                if required && let Err(error) = result {
                    return Err(error.into_admin_error());
                }
                Ok((index, (instance, identity, middleware, result)))
            },
        ))
        .buffer_unordered(super::configuration::MAXIMUM_PARALLEL_PREPARATIONS)
        .try_collect::<BTreeMap<_, _>>()
        .await?;
        for (instance, identity, middleware, result) in prepared.into_values() {
            match result {
                Ok((candidate, provider)) => {
                    if let Some((declaration, executor)) = provider {
                        contributions.models.extend(executor.models.iter().cloned());
                        endpoints.extend(executor.endpoints());
                        providers.push(declaration);
                        executors.push(Arc::new(executor));
                    }
                    index.insert(identity, Arc::downgrade(&candidate));
                    contributions.append(candidate.contributions.clone());
                    sessions.push(candidate);
                }
                Err(
                    error @ (InstancePreparationError::UnloadablePackage(_)
                    | InstancePreparationError::IncompatiblePackage(_)),
                ) => {
                    let (code, message) = match error {
                        InstancePreparationError::IncompatiblePackage(reason) => {
                            ("version_incompatible", format!("插件版本不兼容：{reason}"))
                        }
                        other => (
                            "package_unloadable",
                            other.into_admin_error().message().to_owned(),
                        ),
                    };
                    tracing::error!(
                        event = "plugin.instance.quarantined",
                        instance_id = instance.id,
                        reason = message,
                        "插件未通过启动兼容检查，未挂载任何能力"
                    );
                    // 包无法装载时没有可执行能力，不能发布全局拒绝占位阻断宿主
                    failures.insert(
                        instance.id.clone(),
                        PluginInstanceRuntimeFailure {
                            code: code.to_owned(),
                            message,
                        },
                    );
                }
                Err(InstancePreparationError::Failed(error)) => {
                    // 恢复失败只隔离该实例；绑定的拒绝策略仍保留，不能绕过认证或必需处理
                    contributions
                        .policy_entries
                        .extend(crate::adapter::policy::unavailable_entries(&instance)?);
                    contributions.middleware_entries.extend(
                        crate::adapter::middleware::unavailable_entries(
                            &instance,
                            middleware.as_ref(),
                        )?,
                    );
                    contributions.upstream_entries.extend(
                        crate::adapter::upstream_adapter::unavailable_entries(&instance)?,
                    );
                    if let Some(entry) =
                        crate::adapter::frontend_authentication::unavailable_entry(&instance)
                    {
                        contributions.authentication_entries.push(entry);
                    }
                    failures.insert(instance.id.clone(), runtime_failure_from_admin(&error));
                }
            }
        }
        let PreparedContributions {
            observer_entries,
            commands,
            management,
            policy_entries,
            middleware_entries,
            upstream_entries,
            authentication_entries,
            model_aliases,
            models,
        } = contributions;
        crate::adapter::catalog::validate_models(&model_aliases, &models)?;
        let endpoints = (!endpoints.is_empty())
            .then(|| gateway_core::routing::EndpointRegistry::new(endpoints))
            .transpose()
            .map_err(|_| RuntimeError::EndpointConflict)?;
        let id = ExtensionSetId::new(uuid::Uuid::new_v4().to_string())
            .map_err(|_| AdminError::internal("插件集合 ID 无效"))?;
        let observers = crate::adapter::observer::PluginObserverPlan::compile(
            observer_entries,
            self.config
                .rpc_limits
                .maximum_calls
                .min(self.config.rpc_limits.maximum_executing_calls),
            self.config.rpc_limits.maximum_observer_queue_bytes,
        )
        .map(|plan| {
            self.extensions
                .observers
                .register(id.clone(), plan)
                .map_err(|_| RuntimeError::ObserverConflict)
        })
        .transpose()?;
        let policies = crate::adapter::policy::PluginRequestPolicyPlan::compile(policy_entries)?
            .map(|plan| {
                self.extensions
                    .policies
                    .register(id.clone(), plan)
                    .map_err(|_| RuntimeError::PolicyConflict)
            })
            .transpose()?;
        let middleware =
            crate::adapter::middleware::PluginMiddlewarePlan::compile(middleware_entries)
                .map(|plan| plan as Arc<dyn gateway_core::engine::middleware::MiddlewarePlan>);
        let upstream_adapters =
            crate::adapter::upstream_adapter::PluginUpstreamAdapterPlan::compile(upstream_entries);
        let execution =
            if middleware.is_some() || upstream_adapters.is_some() || !executors.is_empty() {
                let registry = gateway_core::engine::provider::ProviderRegistry::new(executors)
                    .map_err(|_| RuntimeError::DuplicateProvider)?;
                Some(
                    self.extensions
                        .execution
                        .register(
                            id.clone(),
                            Arc::new(gateway_core::engine::extensions::ExecutionExtensionPlans {
                                middleware,
                                upstream_adapters,
                                providers: registry,
                            }),
                        )
                        .map_err(|_| RuntimeError::PlanConflict)?,
                )
            } else {
                None
            };
        let authentication =
            crate::adapter::frontend_authentication::PluginFrontendAuthenticationPlan::compile(
                authentication_entries,
            )?
            .map(|plan| {
                self.extensions
                    .authentications
                    .register(id.clone(), plan)
                    .map_err(|_| RuntimeError::AuthPlanConflict)
            })
            .transpose()?;
        let set = Arc::new(PreparedSet {
            id,
            _observers: observers,
            _policies: policies,
            _execution: execution,
            _authentication: authentication,
            sessions,
            commands,
            management,
            failures,
            providers,
            endpoints,
            model_aliases,
            models,
            shutting_down: self.generations.shutting_down.clone(),
        });
        Ok(self.generations.register(fingerprint, set).await)
    }
}
#[async_trait]
impl PluginPreparation for PluginRuntime {
    async fn configuration_ready(
        &self,
        instance: PluginInstance,
        metadata: &gateway_admin::model::plugins::PluginArtifactMetadata,
    ) -> Result<bool, AdminError> {
        if instance.artifact_sha256 != metadata.sha256 {
            return Err(RuntimeError::ArtifactMismatch.into());
        }
        // 安装时已验证声明；只读列表不重新解包，CPU 工作仍受统一校验容量约束
        let slot = self.validation.acquire().await?;
        let schema = metadata.configuration_schema.clone();
        let secret_fields = metadata.secret_fields.iter().cloned().collect();
        let schemas = Arc::clone(&self.validation.schemas);
        tokio::task::spawn_blocking(move || {
            let _slot = slot;
            super::configuration::configuration_ready(&instance, &schema, &secret_fields, &schemas)
        })
        .await
        .map_err(|_| AdminError::internal("插件校验任务失败"))?
    }

    fn configuration_change(&self, digest: &str) -> Box<dyn PluginConfigurationChange + '_> {
        Box::new(super::change::ConfigurationChange::new(self, digest))
    }

    async fn prepare(
        &self,
        snapshot: PluginInstanceSnapshot,
    ) -> Result<ExtensionSetReference, AdminError> {
        self.prepare_snapshot(snapshot, None, Some(Candidate::default()))
            .await
    }

    async fn prepare_confirmed(
        &self,
        snapshot: PluginInstanceSnapshot,
        confirmation: PluginCompatibilityConfirmation,
    ) -> Result<ExtensionSetReference, AdminError> {
        self.prepare_snapshot(
            snapshot,
            None,
            Some(Candidate {
                confirmation: Some(&confirmation),
                checked: None,
            }),
        )
        .await
    }
}

impl ExtensionPreparationPort for PluginRuntime {
    fn prepare_with_request_body_limit(
        &self,
        revision: ConfigRevision,
        request_body_limit: usize,
    ) -> BoxFuture<'_, Result<ExtensionSetReference, ExtensionPreparationError>> {
        self.prepare_revision(revision, Some(request_body_limit))
    }

    fn prepare(
        &self,
        revision: ConfigRevision,
    ) -> BoxFuture<'_, Result<ExtensionSetReference, ExtensionPreparationError>> {
        self.prepare_revision(revision, None)
    }
}

impl PluginRuntime {
    fn prepare_revision(
        &self,
        revision: ConfigRevision,
        request_body_limit: Option<usize>,
    ) -> BoxFuture<'_, Result<ExtensionSetReference, ExtensionPreparationError>> {
        Box::pin(async move {
            let snapshot = self
                .store
                .load_instances()
                .await
                .map_err(|_| ExtensionPreparationError)?;
            if snapshot.config_revision.get() != revision.get() {
                return Err(ExtensionPreparationError);
            }
            self.prepare_snapshot(snapshot, request_body_limit, None)
                .await
                .map_err(|_| ExtensionPreparationError)
        })
    }
}
