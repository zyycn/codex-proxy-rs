//! 插件实例配置、版本变更与私有状态迁移的用例测试

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use async_trait::async_trait;
use futures::future::BoxFuture;
use gateway_admin::{
    PluginDistributionPorts, PluginsService,
    model::{
        AdminError, AdminErrorKind, MutationActor, MutationContext, Revision,
        plugins::{
            InspectedPluginArtifact, InstalledPluginArtifact, PluginArtifactMetadata,
            PluginArtifactMutation, PluginContribution, PluginSource,
            distribution::{PluginSourceBinding, SourceCredential, SourceCredentialInfo},
            instances::{
                ConfigurePluginInstance, PluginCapabilityBinding, PluginFailurePolicy,
                PluginInstance, PluginInstanceMutation, PluginInstanceReplacement,
                PluginInstanceRuntime, PluginInstanceRuntimeFailure, PluginInstanceRuntimeStatus,
                PluginInstanceSnapshot, PluginVersionConfiguration, RollbackPluginInstance,
            },
            state::{
                ApplyPluginStateMigration, DeletePluginState, PluginStateCommit,
                PluginStateConfiguration, PluginStateMigrationBatch, PluginStateMigrationNamespace,
                PluginStateOwner, PluginStateOwnerRequest, PluginStateRecord, PluginStateSchema,
                PluginStateTransition, PluginStateWrite, PutPluginState,
            },
        },
    },
    ports::{
        plugins::{
            PluginPreparation, PluginStateStore, PluginStateStoreError, PluginStateStoreErrorKind,
            PluginStateStoreResult, PluginStore,
        },
        store::{AdminStoreError, AdminStoreErrorKind, AdminStoreResult},
    },
};
use gateway_core::routing::extensions::{ExtensionSetId, ExtensionSetLease, ExtensionSetReference};
use gateway_core::{
    routing::ConfigRevision,
    runtime::{RuntimeSnapshotHandle, SnapshotControl},
};
use serde_json::json;

use super::TestPluginPorts;

mod configuration;
mod queries;

const OLD_ARTIFACT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const NEW_ARTIFACT: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

#[derive(Clone, Copy)]
enum MigrationBehavior {
    Succeed,
    Fail,
    ConcurrentChangeThenFail,
}

#[async_trait]
impl gateway_admin::ports::plugins::PluginPackageInspector for LifecycleFixture {
    fn compatibility_host_fingerprint(&self) -> Result<String, AdminError> {
        Ok("test-host".into())
    }

    fn api_deprecations(
        &self,
        metadata: &PluginArtifactMetadata,
    ) -> Result<Vec<gateway_admin::model::plugins::instances::PluginApiDeprecation>, AdminError>
    {
        Ok(metadata
            .contributes
            .get("middleware")
            .filter(|declaration| declaration.version == 3)
            .map(
                |_| gateway_admin::model::plugins::instances::PluginApiDeprecation {
                    capability: "middleware".into(),
                    version: 3,
                    replacement_version: 4,
                    introduced_in: None,
                    remaining_releases: 7,
                    migration: "使用 fast_mode".into(),
                },
            )
            .into_iter()
            .collect())
    }
    async fn compatibility_warning(
        &self,
        archive: Arc<[u8]>,
        digest: String,
    ) -> Result<Option<String>, AdminError> {
        let gate = self.inspection_gate.lock().unwrap().clone();
        if let Some(gate) = gate.filter(|gate| gate.digest == digest) {
            gate.started.notify_one();
            gate.release.notified().await;
        }
        self.inspect(archive, Some(digest)).await?;
        Ok(self.data.lock().unwrap().compatibility_warning.clone())
    }
    async fn inspect(
        &self,
        archive: Arc<[u8]>,
        digest: Option<String>,
    ) -> Result<InspectedPluginArtifact, AdminError> {
        let data = self.data.lock().unwrap();
        if let Some(kind) = data.inspection_error {
            return Err(AdminError::new(kind, "插件包无法解析"));
        }
        let metadata = data
            .artifacts
            .iter()
            .find(|item| Some(&item.metadata.sha256) == digest.as_ref())
            .unwrap()
            .metadata
            .clone();
        Ok(InspectedPluginArtifact { metadata, archive })
    }
}

struct SavedInstance {
    artifact_sha256: String,
    enabled: bool,
    transition_id: Option<String>,
}

struct FixtureData {
    snapshot: PluginInstanceSnapshot,
    artifacts: Vec<InstalledPluginArtifact>,
    artifact_reads: usize,
    archive_reads: usize,
    inspection_error: Option<AdminErrorKind>,
    compatibility_warning: Option<String>,
    change_during_artifact_read: bool,
    fail_preparation: bool,
    configuration_ready: bool,
    prepared_snapshots: Vec<PluginInstanceSnapshot>,
    saves: Vec<SavedInstance>,
    history: BTreeMap<String, PluginVersionConfiguration>,
    aborted: usize,
    transition_active: bool,
    fail_reload_after_migration: bool,
    fail_next_load: bool,
    activated: usize,
    quiesced: usize,
    diagnostics: Option<BTreeMap<String, PluginInstanceRuntime>>,
}

struct LifecycleFixture {
    behavior: MigrationBehavior,
    data: Mutex<FixtureData>,
    next_prepared: AtomicU64,
    inspection_gate: Mutex<Option<Arc<InspectionGate>>>,
}

struct InspectionGate {
    digest: String,
    started: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl LifecycleFixture {
    fn new(behavior: MigrationBehavior) -> Arc<Self> {
        Arc::new(Self {
            inspection_gate: Mutex::new(None),
            behavior,
            data: Mutex::new(FixtureData {
                snapshot: PluginInstanceSnapshot {
                    config_revision: revision(10),
                    instances: vec![PluginInstance {
                        id: "00000000-0000-7000-8000-000000000001".into(),
                        name: "previous".into(),
                        artifact_sha256: OLD_ARTIFACT.into(),
                        enabled: true,
                        trusted_process: true,
                        configuration: json!({}),
                        secrets: Default::default(),

                        bindings: vec![],
                        revision: revision(10),
                    }],
                },
                artifacts: vec![
                    artifact(OLD_ARTIFACT, "test.lifecycle", "2.0.0"),
                    artifact(NEW_ARTIFACT, "test.lifecycle", "1.0.0"),
                ],
                artifact_reads: 0,
                archive_reads: 0,
                inspection_error: None,
                compatibility_warning: None,
                change_during_artifact_read: false,
                fail_preparation: false,
                configuration_ready: true,
                prepared_snapshots: vec![],
                saves: vec![],
                history: BTreeMap::from([(
                    NEW_ARTIFACT.into(),
                    PluginVersionConfiguration {
                        configuration: json!({"oldVersion": true}),
                        secrets: BTreeMap::from([("token".into(), "old-version-secret".into())]),
                        bindings: vec![],
                    },
                )]),
                aborted: 0,
                transition_active: false,
                fail_reload_after_migration: false,
                fail_next_load: false,
                activated: 0,
                quiesced: 0,
                diagnostics: None,
            }),
            next_prepared: AtomicU64::new(1),
        })
    }

    fn snapshot(&self) -> PluginInstanceSnapshot {
        self.data.lock().unwrap().snapshot.clone()
    }

    fn save(
        &self,
        mut instance: PluginInstance,
        expected: Revision,
        transition_id: Option<String>,
        replacements: &[PluginInstanceReplacement],
    ) -> AdminStoreResult<PluginInstanceMutation> {
        let mut data = self.data.lock().unwrap();
        if data.snapshot.config_revision != expected {
            return Err(admin_error(AdminStoreErrorKind::Conflict));
        }
        let next = revision(expected.get() + 1);
        for replacement in replacements {
            let current = data
                .snapshot
                .instances
                .iter_mut()
                .find(|item| item.id == replacement.id)
                .unwrap();
            assert!(current.enabled);
            assert_eq!(current.revision.get(), replacement.expected_revision);
            current.enabled = false;
            current.revision = next;
        }
        if instance.enabled {
            data.history.insert(
                instance.artifact_sha256.clone(),
                PluginVersionConfiguration {
                    configuration: instance.configuration.clone(),
                    secrets: instance.secrets.clone(),
                    bindings: instance.bindings.clone(),
                },
            );
        }
        instance.revision = next;
        data.snapshot.config_revision = next;
        data.snapshot
            .instances
            .retain(|current| current.id != instance.id);
        data.snapshot.instances.push(instance.clone());
        if transition_id.is_some() {
            data.transition_active = false;
        }
        data.saves.push(SavedInstance {
            artifact_sha256: instance.artifact_sha256.clone(),
            enabled: instance.enabled,
            transition_id,
        });
        Ok(PluginInstanceMutation {
            config_revision: next,
            instance,
        })
    }
}

struct Lease;

impl ExtensionSetLease for Lease {
    fn is_ready(&self) -> bool {
        true
    }
}

#[async_trait]
impl PluginPreparation for LifecycleFixture {
    async fn prepare_confirmed(
        &self,
        snapshot: PluginInstanceSnapshot,
        confirmation: gateway_admin::model::plugins::instances::PluginCompatibilityConfirmation,
    ) -> Result<ExtensionSetReference, AdminError> {
        assert_eq!(confirmation.host_fingerprint, "test-host");
        assert!(
            snapshot
                .instances
                .iter()
                .any(|instance| instance.id == confirmation.instance_id
                    && instance.artifact_sha256 == confirmation.artifact_sha256)
        );
        self.prepare(snapshot).await
    }

    fn configuration_change(
        &self,
        digest: &str,
    ) -> Box<dyn gateway_admin::ports::plugins::PluginConfigurationChange + '_> {
        Box::new(super::TestConfigurationChange(self, digest.to_owned()))
    }

    async fn configuration_ready(
        &self,
        instance: PluginInstance,
        metadata: &gateway_admin::model::plugins::PluginArtifactMetadata,
    ) -> Result<bool, AdminError> {
        assert_eq!(instance.artifact_sha256, metadata.sha256);
        Ok(self.data.lock().unwrap().configuration_ready)
    }

    async fn validate(
        &self,
        instance: PluginInstance,
    ) -> Result<PluginStateConfiguration, AdminError> {
        Ok(state(if instance.artifact_sha256 == OLD_ARTIFACT {
            1
        } else {
            2
        }))
    }

    async fn prepare(
        &self,
        snapshot: PluginInstanceSnapshot,
    ) -> Result<ExtensionSetReference, AdminError> {
        let mut data = self.data.lock().unwrap();
        if data.fail_preparation {
            return Err(AdminError::invalid("候选配置准备失败"));
        }
        assert!(
            snapshot
                .instances
                .iter()
                .all(|instance| instance.revision <= snapshot.config_revision),
            "候选集合必须包含本次实例变更的 revision，才能严格拒绝目标插件启动失败"
        );
        data.prepared_snapshots.push(snapshot);
        let id = self.next_prepared.fetch_add(1, Ordering::Relaxed);
        Ok(ExtensionSetReference::new(
            ExtensionSetId::new(format!("state-candidate-{id}")).unwrap(),
            Arc::new(Lease),
        ))
    }
}

#[async_trait]
impl gateway_admin::ports::plugins::PluginRuntimeDiagnostics for LifecycleFixture {
    async fn runtime_diagnostics(
        &self,
        _: &PluginInstanceSnapshot,
        _: Option<u64>,
        _: Option<&ExtensionSetReference>,
    ) -> Option<BTreeMap<String, PluginInstanceRuntime>> {
        self.data.lock().unwrap().diagnostics.clone()
    }
}

#[async_trait]
impl gateway_admin::ports::plugins::PluginStateLifecycle for LifecycleFixture {
    async fn activate_state(
        &self,
        _: &ExtensionSetReference,
        _: &PluginInstance,
    ) -> Result<(), AdminError> {
        self.data.lock().unwrap().activated += 1;
        Ok(())
    }

    async fn quiesce_instance(&self, _: &str, _: &str, _: Revision) {
        self.data.lock().unwrap().quiesced += 1;
    }

    async fn migrate_state(
        &self,
        _: &ExtensionSetReference,
        _: PluginStateTransition,
    ) -> Result<(), AdminError> {
        match self.behavior {
            MigrationBehavior::Succeed => {
                let mut data = self.data.lock().unwrap();
                data.fail_next_load = std::mem::take(&mut data.fail_reload_after_migration);
                Ok(())
            }
            MigrationBehavior::Fail => Err(AdminError::invalid("migration fixture failed")),
            MigrationBehavior::ConcurrentChangeThenFail => {
                let mut data = self.data.lock().unwrap();
                let next = revision(data.snapshot.config_revision.get() + 1);
                data.snapshot.config_revision = next;
                let instance = &mut data.snapshot.instances[0];
                instance.name = "concurrent edit".into();
                instance.revision = next;
                Err(AdminError::invalid("migration fixture failed"))
            }
        }
    }
}

#[async_trait]
impl PluginStateStore for LifecycleFixture {
    async fn load_owner(
        &self,
        _: PluginStateOwnerRequest,
    ) -> PluginStateStoreResult<Option<PluginStateOwner>> {
        state_unavailable()
    }

    async fn get(
        &self,
        _: &PluginStateOwner,
        _: &str,
        _: &str,
    ) -> PluginStateStoreResult<Option<PluginStateRecord>> {
        state_unavailable()
    }

    async fn put(
        &self,
        _: &PluginStateOwner,
        _: PutPluginState,
    ) -> PluginStateStoreResult<PluginStateWrite> {
        state_unavailable()
    }

    async fn delete(
        &self,
        _: &PluginStateOwner,
        _: DeletePluginState,
    ) -> PluginStateStoreResult<bool> {
        state_unavailable()
    }

    async fn transition_required(
        &self,
        _: &str,
        target: &PluginStateConfiguration,
    ) -> PluginStateStoreResult<bool> {
        Ok(target.namespaces[0].schema_version == 2)
    }

    async fn begin_transition(
        &self,
        instance_id: &str,
        expected_instance_revision: Revision,
        artifact_sha256: &str,
        _: PluginStateConfiguration,
    ) -> PluginStateStoreResult<PluginStateTransition> {
        let mut data = self.data.lock().unwrap();
        let current = data
            .snapshot
            .instances
            .iter()
            .find(|item| item.id == instance_id);
        if data.transition_active
            || current
                .is_none_or(|item| item.enabled || item.revision != expected_instance_revision)
            || artifact_sha256 != NEW_ARTIFACT
        {
            return Err(PluginStateStoreError::new(
                PluginStateStoreErrorKind::Conflict,
            ));
        }
        data.transition_active = true;
        Ok(PluginStateTransition {
            id: "00000000-0000-7000-8000-000000000002".into(),
            instance_id: instance_id.into(),
            artifact_sha256: artifact_sha256.into(),
            namespaces: vec![PluginStateMigrationNamespace {
                namespace: "cache".into(),
                from_schema_version: 1,
                to_schema_version: 2,
            }],
            guard: Arc::new(()),
        })
    }

    async fn migration_batch(
        &self,
        _: &str,
        _: &str,
        _: u32,
    ) -> PluginStateStoreResult<PluginStateMigrationBatch> {
        state_unavailable()
    }

    async fn apply_migration_batch(
        &self,
        _: ApplyPluginStateMigration,
    ) -> PluginStateStoreResult<()> {
        state_unavailable()
    }

    async fn abort_transition(&self, _: &str) -> PluginStateStoreResult<()> {
        let mut data = self.data.lock().unwrap();
        data.aborted += 1;
        data.transition_active = false;
        Ok(())
    }
}

#[async_trait]
impl PluginStore for LifecycleFixture {
    async fn management_target_is_current(
        &self,
        target: &gateway_admin::model::plugins::management::PluginManagementTarget,
    ) -> AdminStoreResult<bool> {
        Ok(self
            .load_instances()
            .await?
            .instances
            .iter()
            .any(|instance| {
                instance.enabled
                    && instance.trusted_process
                    && instance.id == target.instance_id
                    && instance.artifact_sha256 == target.artifact_sha256
                    && instance.revision.get() == target.revision
            }))
    }
    async fn load_instances(&self) -> AdminStoreResult<PluginInstanceSnapshot> {
        let mut data = self.data.lock().unwrap();
        if std::mem::take(&mut data.fail_next_load) {
            return Err(admin_error(AdminStoreErrorKind::Unavailable));
        }
        Ok(data.snapshot.clone())
    }

    async fn load_version_configuration(
        &self,
        _: &str,
        digest: &str,
    ) -> AdminStoreResult<Option<PluginVersionConfiguration>> {
        Ok(self.data.lock().unwrap().history.get(digest).cloned())
    }
    async fn configuration_versions(&self, _: &str) -> AdminStoreResult<Vec<String>> {
        Ok(self.data.lock().unwrap().history.keys().cloned().collect())
    }

    async fn save_instance(
        &self,
        instance: PluginInstance,
        expected_revision: Revision,
        _: &MutationContext,
    ) -> AdminStoreResult<PluginInstanceMutation> {
        self.save(instance, expected_revision, None, &[])
    }

    async fn save_instance_with_state(
        &self,
        instance: PluginInstance,
        expected_revision: Revision,
        state: PluginStateCommit,
        _: &MutationContext,
    ) -> AdminStoreResult<PluginInstanceMutation> {
        self.save(instance, expected_revision, state.transition_id, &[])
    }

    async fn save_instance_replacing(
        &self,
        instance: PluginInstance,
        expected_revision: Revision,
        state: PluginStateCommit,
        replacements: &[PluginInstanceReplacement],
        _: &MutationContext,
    ) -> AdminStoreResult<PluginInstanceMutation> {
        self.save(
            instance,
            expected_revision,
            state.transition_id,
            replacements,
        )
    }

    async fn delete_instance(
        &self,
        id: &str,
        expected: Revision,
        _: &MutationContext,
    ) -> AdminStoreResult<Revision> {
        let mut data = self.data.lock().unwrap();
        assert_eq!(data.snapshot.config_revision, expected);
        let idx = data
            .snapshot
            .instances
            .iter()
            .position(|i| i.id == id && !i.enabled)
            .unwrap();
        data.snapshot.instances.remove(idx);
        data.snapshot.config_revision = revision(expected.get() + 1);
        Ok(data.snapshot.config_revision)
    }

    async fn list_update_sources(&self) -> AdminStoreResult<Vec<PluginSourceBinding>> {
        Err(admin_error(AdminStoreErrorKind::Unavailable))
    }

    async fn change_update_source(
        &self,
        _: PluginSourceBinding,
        _: &MutationContext,
    ) -> AdminStoreResult<Revision> {
        Err(admin_error(AdminStoreErrorKind::Unavailable))
    }

    async fn list_source_credentials(&self) -> AdminStoreResult<Vec<SourceCredentialInfo>> {
        Err(admin_error(AdminStoreErrorKind::Unavailable))
    }

    async fn load_source_credential(&self, _: &str) -> AdminStoreResult<SourceCredential> {
        Err(admin_error(AdminStoreErrorKind::Unavailable))
    }

    async fn save_source_credential(
        &self,
        _: SourceCredential,
        _: &MutationContext,
    ) -> AdminStoreResult<Revision> {
        Err(admin_error(AdminStoreErrorKind::Unavailable))
    }

    async fn delete_source_credential(
        &self,
        _: &str,
        _: &MutationContext,
    ) -> AdminStoreResult<Revision> {
        Err(admin_error(AdminStoreErrorKind::Unavailable))
    }

    async fn load_plugin_inventory(
        &self,
        scope: gateway_admin::model::plugins::catalog::PluginViewScope<'_>,
    ) -> AdminStoreResult<gateway_admin::model::plugins::catalog::PluginInventory> {
        use gateway_admin::model::plugins::catalog::{
            PluginArtifactGroup, PluginInventory, PluginViewScope,
        };
        let mut snapshot = self.load_instances().await?;
        let plugin_id = match scope {
            PluginViewScope::Detail(id) => Some(id),
            _ => None,
        };
        let mut artifacts = self.data.lock().unwrap().artifacts.clone();
        artifacts.retain(|a| plugin_id.is_none_or(|id| id == a.metadata.plugin_id));
        artifacts.sort_by_key(|a| std::cmp::Reverse(a.installed_at));
        let mut groups: Vec<PluginArtifactGroup> = vec![];
        for a in &artifacts {
            if let Some(g) = groups
                .iter_mut()
                .find(|g| g.plugin_id == a.metadata.plugin_id)
            {
                g.version_count += 1;
                g.has_accepted |= a.accepted_at.is_some();
            } else {
                groups.push(PluginArtifactGroup {
                    plugin_id: a.metadata.plugin_id.clone(),
                    latest_sha256: a.metadata.sha256.clone(),
                    version_count: 1,
                    has_accepted: a.accepted_at.is_some(),
                    has_builtin: false,
                });
            }
        }
        snapshot.instances.retain(|i| {
            artifacts
                .iter()
                .any(|a| a.metadata.sha256 == i.artifact_sha256)
        });
        Ok(PluginInventory {
            snapshot,
            groups,
            artifacts: artifacts
                .into_iter()
                .map(|a| (a.metadata.sha256.clone(), a))
                .collect(),
        })
    }
    async fn query_artifacts(
        &self,
        plugin_id: Option<&str>,
        digests: Option<&[String]>,
    ) -> AdminStoreResult<Vec<InstalledPluginArtifact>> {
        let mut data = self.data.lock().unwrap();
        data.artifact_reads += 1;
        if data.change_during_artifact_read {
            let next = revision(data.snapshot.config_revision.get() + 1);
            data.snapshot.config_revision = next;
            data.snapshot.instances[0].revision = next;
            data.snapshot.instances[0].name = "concurrent edit".into();
        }
        let mut artifacts = data.artifacts.clone();
        artifacts.retain(|a| {
            plugin_id.is_none_or(|id| id == a.metadata.plugin_id)
                && digests.is_none_or(|d| d.contains(&a.metadata.sha256))
        });
        Ok(artifacts)
    }

    async fn load_artifact(&self, digest: &str) -> AdminStoreResult<InspectedPluginArtifact> {
        let mut data = self.data.lock().unwrap();
        data.archive_reads += 1;
        let metadata = data
            .artifacts
            .iter()
            .find(|item| item.metadata.sha256 == digest)
            .unwrap()
            .metadata
            .clone();
        Ok(InspectedPluginArtifact {
            metadata,
            archive: Arc::from([1_u8]),
        })
    }

    async fn install_artifact(
        &self,
        _: InspectedPluginArtifact,
        _: PluginSource,
        _: &MutationContext,
    ) -> AdminStoreResult<PluginArtifactMutation> {
        Err(admin_error(AdminStoreErrorKind::Unavailable))
    }

    async fn accept_artifact(
        &self,
        _: &str,
        _: &MutationContext,
    ) -> AdminStoreResult<PluginArtifactMutation> {
        Err(admin_error(AdminStoreErrorKind::Unavailable))
    }

    async fn delete_artifact(
        &self,
        digest: &str,
        _: &MutationContext,
    ) -> AdminStoreResult<Revision> {
        let mut data = self.data.lock().unwrap();
        assert!(
            !data
                .snapshot
                .instances
                .iter()
                .any(|i| i.artifact_sha256 == digest)
        );
        data.artifacts.retain(|item| item.metadata.sha256 != digest);
        data.snapshot.config_revision = revision(data.snapshot.config_revision.get() + 1);
        Ok(data.snapshot.config_revision)
    }
}

#[derive(Default)]
struct Published {
    revisions: Mutex<Vec<u64>>,
}

impl SnapshotControl for Published {
    fn publish_committed(&self, revision: ConfigRevision) -> BoxFuture<'_, ()> {
        self.revisions.lock().unwrap().push(revision.get());
        Box::pin(async {})
    }
}

fn service(fixture: Arc<LifecycleFixture>, published: Arc<Published>) -> PluginsService {
    PluginsService::new(
        fixture.clone(),
        fixture.clone(),
        PluginDistributionPorts::new(Arc::new(TestPluginPorts), Arc::new(TestPluginPorts)),
        published,
        fixture.clone(),
        RuntimeSnapshotHandle::default(),
        fixture,
    )
}

fn state(version: u32) -> PluginStateConfiguration {
    PluginStateConfiguration {
        namespaces: vec![PluginStateSchema {
            namespace: "cache".into(),
            schema_version: version,
            schema_sha256: char::from_digit(version, 16)
                .unwrap()
                .to_string()
                .repeat(64),
            schema: json!({"type":"object"}),
            maximum_records: 16,
            maximum_bytes: 1024,
            maximum_value_bytes: 128,
            migrates_from: (version == 2).then_some(1).into_iter().collect(),
        }],
    }
}

fn artifact(digest: &str, plugin_id: &str, version: &str) -> InstalledPluginArtifact {
    InstalledPluginArtifact {
        metadata: PluginArtifactMetadata {
            plugin_id: plugin_id.into(),
            version: version.into(),
            name: plugin_id.strip_prefix("test.").unwrap_or(plugin_id).into(),
            display_name: "Lifecycle fixture".into(),
            publisher: "test".into(),
            author: None,
            description: String::new(),
            license: "MIT".into(),
            sha256: digest.into(),
            platforms: vec!["linux/x86_64".into()],
            icon: None,
            contributes: BTreeMap::from([(
                "middleware".into(),
                PluginContribution {
                    omit_body_at: Default::default(),
                    http_paths: Default::default(),
                    websocket_error_codes: Default::default(),
                    id: format!("{plugin_id}.middleware"),
                    version: 1,
                    stages: vec!["request".into()],
                    input_formats: Vec::new(),
                    output_formats: Vec::new(),
                },
            )]),

            configuration_schema: json!({"type":"object"}),
            secret_fields: vec![],
            state_namespaces: vec![],
        },
        source: PluginSource::Upload,
        installed_at: chrono::Utc::now(),
        accepted_at: Some(chrono::Utc::now()),
    }
}

fn rollback_input() -> RollbackPluginInstance {
    RollbackPluginInstance {
        artifact_sha256: NEW_ARTIFACT.into(),
        expected_revision: 10,
    }
}

fn input() -> ConfigurePluginInstance {
    ConfigurePluginInstance {
        compatibility_confirmation: None,
        replace_instances: Vec::new(),
        creation_id: None,
        expected_revision: None,
        name: "upgraded".into(),
        artifact_sha256: NEW_ARTIFACT.into(),
        enabled: true,
        configuration: json!({}),
        secrets: Default::default(),
        bindings: vec![],
    }
}

#[tokio::test]
async fn instance_list_checks_shared_artifact_compatibility_once() {
    let fixture = LifecycleFixture::new(MigrationBehavior::Succeed);
    let mut second = fixture.snapshot().instances[0].clone();
    second.id = "00000000-0000-7000-8000-000000000002".into();
    second.enabled = false;
    fixture.data.lock().unwrap().snapshot.instances.push(second);
    let views = service(fixture.clone(), Arc::new(Published::default()))
        .instances()
        .await
        .unwrap();
    assert_eq!(views.len(), 2);
    assert!(views.iter().all(|view| !view.configuration_required));
    assert_eq!(fixture.data.lock().unwrap().artifact_reads, 0);
    assert_eq!(fixture.data.lock().unwrap().archive_reads, 1);
}

#[tokio::test]
async fn enable_replacement_prepares_and_publishes_one_atomic_switch() {
    let fixture = LifecycleFixture::new(MigrationBehavior::Succeed);
    let published = Arc::new(Published::default());
    let service = service(fixture.clone(), published.clone());
    let previous = fixture.snapshot().instances[0].clone();
    let mut request = input();
    request.replace_instances = vec![PluginInstanceReplacement {
        id: previous.id.clone(),
        expected_revision: 10,
    }];
    let result = service
        .configure_instance(None, request, &context())
        .await
        .unwrap();
    let data = fixture.data.lock().unwrap();
    assert_eq!(data.saves.len(), 1);
    assert_eq!(*published.revisions.lock().unwrap(), vec![11]);
    for snapshot in data.prepared_snapshots.iter().chain([&data.snapshot]) {
        let old = snapshot
            .instances
            .iter()
            .find(|item| item.id == previous.id)
            .unwrap();
        let current = snapshot
            .instances
            .iter()
            .find(|item| item.id == result.instance.id)
            .unwrap();
        assert!(!old.enabled);
        assert!(current.enabled);
        assert_eq!(old.revision, current.revision);
        assert_eq!(old.configuration, previous.configuration);
        assert_eq!(old.artifact_sha256, previous.artifact_sha256);
    }
}

#[tokio::test]
async fn enable_replacement_rejects_stale_or_invalid_confirmation_without_writing() {
    for scenario in [
        "stale",
        "missing",
        "disabled",
        "foreign",
        "duplicate",
        "self",
        "save_disabled",
    ] {
        let fixture = LifecycleFixture::new(MigrationBehavior::Succeed);
        let published = Arc::new(Published::default());
        let service = service(fixture.clone(), published.clone());
        let previous = fixture.snapshot().instances[0].clone();
        let mut request = input();
        request.replace_instances = vec![PluginInstanceReplacement {
            id: previous.id.clone(),
            expected_revision: 10,
        }];
        let mut target_id = None;
        match scenario {
            "stale" => request.replace_instances[0].expected_revision = 9,
            "missing" => request.replace_instances[0].id = uuid::Uuid::now_v7().to_string(),
            "disabled" => fixture.data.lock().unwrap().snapshot.instances[0].enabled = false,
            "foreign" => {
                fixture.data.lock().unwrap().artifacts[0].metadata.plugin_id =
                    "another.plugin".into()
            }
            "duplicate" => request
                .replace_instances
                .push(request.replace_instances[0].clone()),
            "self" => target_id = Some(previous.id.as_str()),
            "save_disabled" => request.enabled = false,
            _ => unreachable!(),
        }
        assert!(
            service
                .configure_instance(target_id, request, &context())
                .await
                .is_err(),
            "{scenario}"
        );
        assert!(fixture.data.lock().unwrap().saves.is_empty(), "{scenario}");
        assert!(published.revisions.lock().unwrap().is_empty(), "{scenario}");
    }
}

#[tokio::test]
async fn enable_replacement_preparation_failure_preserves_the_enabled_configuration() {
    let fixture = LifecycleFixture::new(MigrationBehavior::Succeed);
    fixture.data.lock().unwrap().fail_preparation = true;
    let service = service(fixture.clone(), Arc::new(Published::default()));
    let previous = fixture.snapshot().instances[0].clone();
    let mut request = input();
    request.replace_instances = vec![PluginInstanceReplacement {
        id: previous.id.clone(),
        expected_revision: 10,
    }];
    assert!(
        service
            .configure_instance(None, request, &context())
            .await
            .is_err()
    );
    assert!(fixture.data.lock().unwrap().saves.is_empty());
    assert!(fixture.snapshot().instances[0].enabled);
}

#[tokio::test]
async fn enable_replacement_state_migration_only_switches_old_configuration_after_success() {
    for behavior in [MigrationBehavior::Succeed, MigrationBehavior::Fail] {
        let fixture = LifecycleFixture::new(behavior);
        let target_id = fixture.snapshot().instances[0].id.clone();
        let mut old = fixture.snapshot().instances[0].clone();
        old.id = uuid::Uuid::now_v7().to_string();
        {
            let mut data = fixture.data.lock().unwrap();
            data.snapshot.instances[0].enabled = false;
            data.snapshot.instances.push(old.clone());
        }
        let service = service(fixture.clone(), Arc::new(Published::default()));
        let mut request = input();
        request.replace_instances = vec![PluginInstanceReplacement {
            id: old.id.clone(),
            expected_revision: 10,
        }];
        let result = service
            .configure_instance(Some(&target_id), request, &context())
            .await;
        let succeeded = matches!(behavior, MigrationBehavior::Succeed);
        assert_eq!(result.is_ok(), succeeded);
        let snapshot = fixture.snapshot();
        assert_eq!(
            snapshot
                .instances
                .iter()
                .find(|item| item.id == old.id)
                .unwrap()
                .enabled,
            !succeeded
        );
        assert_eq!(
            snapshot
                .instances
                .iter()
                .find(|item| item.id == target_id)
                .unwrap()
                .enabled,
            succeeded
        );
    }
}

#[tokio::test]
async fn configuration_retry_reuses_creation_id_and_rejects_changed_draft() {
    let fixture = LifecycleFixture::new(MigrationBehavior::Succeed);
    let service = service(fixture.clone(), Arc::new(Published::default()));
    let creation_id = "00000000-0000-7000-8000-000000000002";
    let request = || {
        let mut value = input();
        value.creation_id = Some(creation_id.into());
        // 此用例验证创建重试，使用不需要私有状态迁移的固定版本
        value.artifact_sha256 = OLD_ARTIFACT.into();
        value.enabled = false;
        value.secrets =
            serde_json::from_value(json!({"token": "saved-token", "absent": null})).unwrap();
        value
    };
    let created = service
        .configure_instance(None, request(), &context())
        .await
        .unwrap();
    let retried = service
        .configure_instance(None, request(), &context())
        .await
        .unwrap();
    assert_eq!(created.instance.id, creation_id);
    assert_eq!(retried.instance.id, creation_id);
    assert_eq!(fixture.snapshot().instances.len(), 2);
    use secrecy::ExposeSecret as _;
    assert_eq!(
        retried.instance.secrets["token"].expose_secret(),
        "saved-token"
    );
    assert!(!retried.instance.secrets.contains_key("absent"));
    let before = fixture.snapshot().config_revision;
    let mut changed = request();
    changed.name = "changed draft".into();
    let error = service
        .configure_instance(None, changed, &context())
        .await
        .err()
        .unwrap();
    assert_eq!(error.kind(), AdminErrorKind::Conflict);
    assert_eq!(fixture.snapshot().config_revision, before);
    let mut changed = request();
    changed
        .secrets
        .insert("token".into(), Some("different-token".into()));
    let error = service
        .configure_instance(None, changed, &context())
        .await
        .err()
        .unwrap();
    assert_eq!(error.kind(), AdminErrorKind::Conflict);
    assert_eq!(fixture.snapshot().config_revision, before);
}

#[tokio::test]
async fn configuration_update_rejects_stale_revision_without_writing() {
    let fixture = LifecycleFixture::new(MigrationBehavior::Succeed);
    let mut request = input();
    request.expected_revision = Some(9);
    let error = service(fixture.clone(), Arc::new(Published::default()))
        .configure_instance(
            Some("00000000-0000-7000-8000-000000000001"),
            request,
            &context(),
        )
        .await
        .err()
        .unwrap();
    assert_eq!(error.kind(), AdminErrorKind::Conflict);
    assert!(fixture.data.lock().unwrap().saves.is_empty());
}

fn context() -> MutationContext {
    MutationContext {
        actor: MutationActor::System,
        request_id: "state-lifecycle-test".into(),
    }
}

fn revision(value: u64) -> Revision {
    Revision::new(value).unwrap()
}

fn admin_error(kind: AdminStoreErrorKind) -> AdminStoreError {
    AdminStoreError::new(kind, "plugin", "state lifecycle fixture")
}

fn state_unavailable<T>() -> PluginStateStoreResult<T> {
    Err(PluginStateStoreError::new(
        PluginStateStoreErrorKind::Unavailable,
    ))
}

#[tokio::test]
async fn incompatible_state_upgrade_quiesces_migrates_and_promotes_the_target() {
    let fixture = LifecycleFixture::new(MigrationBehavior::Succeed);
    let published = Arc::new(Published::default());
    let result = service(fixture.clone(), published.clone())
        .configure_instance(
            Some("00000000-0000-7000-8000-000000000001"),
            input(),
            &context(),
        )
        .await
        .unwrap();
    assert_eq!(result.config_revision, revision(12));
    assert_eq!(result.instance.artifact_sha256, NEW_ARTIFACT);
    assert!(result.instance.enabled);
    let data = fixture.data.lock().unwrap();
    assert_eq!(data.quiesced, 1);
    assert_eq!(data.activated, 1);
    assert_eq!(data.aborted, 0);
    assert_eq!(data.saves.len(), 2);
    assert_eq!(data.saves[0].artifact_sha256, OLD_ARTIFACT);
    assert!(!data.saves[0].enabled);
    assert!(data.saves[0].transition_id.is_none());
    assert_eq!(data.saves[1].artifact_sha256, NEW_ARTIFACT);
    assert!(data.saves[1].enabled);
    assert!(data.saves[1].transition_id.is_some());
    assert_eq!(published.revisions.lock().unwrap().as_slice(), [11, 12]);
}

#[tokio::test]
async fn failed_state_migration_restores_the_previous_enabled_version_with_cas() {
    let fixture = LifecycleFixture::new(MigrationBehavior::Fail);
    let published = Arc::new(Published::default());
    let error = service(fixture.clone(), published.clone())
        .configure_instance(
            Some("00000000-0000-7000-8000-000000000001"),
            input(),
            &context(),
        )
        .await
        .err()
        .unwrap();
    assert_eq!(error.kind(), AdminErrorKind::Invalid);
    let data = fixture.data.lock().unwrap();
    assert_eq!(data.snapshot.config_revision, revision(12));
    assert_eq!(data.snapshot.instances[0].artifact_sha256, OLD_ARTIFACT);
    assert!(data.snapshot.instances[0].enabled);
    assert_eq!(data.quiesced, 1);
    assert_eq!(data.activated, 1);
    assert_eq!(data.aborted, 1);
    assert_eq!(data.saves.len(), 2);
    assert!(!data.saves[0].enabled);
    assert!(data.saves[1].enabled);
    assert_eq!(published.revisions.lock().unwrap().as_slice(), [11, 12]);
}

#[tokio::test]
async fn reload_failure_after_migration_aborts_restores_and_allows_retry() {
    let fixture = LifecycleFixture::new(MigrationBehavior::Succeed);
    fixture.data.lock().unwrap().fail_reload_after_migration = true;
    let published = Arc::new(Published::default());
    let service = service(fixture.clone(), published.clone());
    let id = "00000000-0000-7000-8000-000000000001";
    let error = service
        .configure_instance(Some(id), input(), &context())
        .await
        .err()
        .unwrap();
    assert_eq!(error.kind(), AdminErrorKind::Unavailable);
    {
        let data = fixture.data.lock().unwrap();
        assert_eq!(data.aborted, 1);
        assert!(!data.transition_active);
        assert!(data.snapshot.instances[0].enabled);
        assert_eq!(data.snapshot.instances[0].artifact_sha256, OLD_ARTIFACT);
        assert_eq!(*published.revisions.lock().unwrap(), [11, 12]);
    }
    let result = service
        .configure_instance(Some(id), input(), &context())
        .await
        .unwrap();
    assert_eq!(result.instance.artifact_sha256, NEW_ARTIFACT);
    assert!(result.instance.enabled);
    assert!(!fixture.data.lock().unwrap().transition_active);
}

#[tokio::test]
async fn failed_state_migration_never_overwrites_a_concurrent_configuration_change() {
    let fixture = LifecycleFixture::new(MigrationBehavior::ConcurrentChangeThenFail);
    let published = Arc::new(Published::default());
    let error = service(fixture.clone(), published.clone())
        .configure_instance(
            Some("00000000-0000-7000-8000-000000000001"),
            input(),
            &context(),
        )
        .await
        .err()
        .unwrap();
    assert_eq!(error.kind(), AdminErrorKind::Conflict);
    let data = fixture.data.lock().unwrap();
    assert_eq!(data.snapshot.config_revision, revision(12));
    assert_eq!(data.snapshot.instances[0].name, "concurrent edit");
    assert_eq!(data.snapshot.instances[0].artifact_sha256, OLD_ARTIFACT);
    assert!(!data.snapshot.instances[0].enabled);
    assert_eq!(data.aborted, 1);
    assert_eq!(data.activated, 0);
    assert_eq!(data.saves.len(), 1, "恢复不能覆盖迁移期间的新配置");
    assert_eq!(published.revisions.lock().unwrap().as_slice(), [11]);
}

#[tokio::test]
async fn rollback_restores_target_configuration_secrets_and_bindings() {
    use secrecy::ExposeSecret as _;

    let fixture = LifecycleFixture::new(MigrationBehavior::Succeed);
    {
        let mut data = fixture.data.lock().unwrap();
        let instance = &mut data.snapshot.instances[0];
        instance.configuration = json!({"label":"retained"});
        instance
            .secrets
            .insert("token".into(), "fixture-secret".into());
        instance.bindings.push(PluginCapabilityBinding {
            contribution: "test.lifecycle.middleware".into(),
            stage: "request".into(),
            order: 7,
            failure_policy: PluginFailurePolicy::Reject,
            client_key_ids: Vec::new(),
            account_group_ids: Vec::new(),
            provider_ids: Vec::new(),
            models: Vec::new(),
            event: None,
            identity_bindings: Vec::new(),
        });
    }
    let before = fixture.snapshot().instances.remove(0);
    let result = service(fixture.clone(), Arc::new(Published::default()))
        .rollback_instance(&before.id, rollback_input(), &context())
        .await
        .unwrap();
    assert_eq!(result.instance.artifact_sha256, NEW_ARTIFACT);
    assert_eq!(result.instance.name, before.name);
    assert_eq!(result.instance.enabled, before.enabled);
    assert_eq!(result.instance.configuration, json!({"oldVersion": true}));
    assert!(result.instance.bindings.is_empty());
    assert_eq!(
        result.instance.secrets["token"].expose_secret(),
        "old-version-secret"
    );
    let data = fixture.data.lock().unwrap();
    assert_eq!(data.quiesced, 1);
    assert_eq!(data.activated, 1);
    assert!(data.saves.last().unwrap().transition_id.is_some());
}

#[tokio::test]
async fn rollback_rejects_stale_confirmation_without_preparing_or_writing() {
    let fixture = LifecycleFixture::new(MigrationBehavior::Succeed);
    let mut input = rollback_input();
    input.expected_revision = 9;
    let error = service(fixture.clone(), Arc::new(Published::default()))
        .rollback_instance(&fixture.snapshot().instances[0].id, input, &context())
        .await
        .err()
        .unwrap();
    assert_eq!(error.kind(), AdminErrorKind::Conflict);
    assert!(fixture.data.lock().unwrap().saves.is_empty());
    assert_eq!(fixture.next_prepared.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn rollback_rejects_foreign_newer_equal_or_uninstalled_artifacts() {
    for (plugin_id, version, installed, expected) in [
        ("test.other-plugin", "1.0.0", true, AdminErrorKind::Invalid),
        ("test.lifecycle", "2.0.1", true, AdminErrorKind::Invalid),
        ("test.lifecycle", "2.0.0", true, AdminErrorKind::Invalid),
        (
            "test.lifecycle",
            "2.0.0+older-build",
            true,
            AdminErrorKind::Invalid,
        ),
        ("test.lifecycle", "1.0.0", false, AdminErrorKind::NotFound),
    ] {
        let fixture = LifecycleFixture::new(MigrationBehavior::Succeed);
        {
            let mut data = fixture.data.lock().unwrap();
            data.artifacts.truncate(1);
            if installed {
                data.artifacts
                    .push(artifact(NEW_ARTIFACT, plugin_id, version));
            }
        }
        let error = service(fixture.clone(), Arc::new(Published::default()))
            .rollback_instance(
                &fixture.snapshot().instances[0].id,
                rollback_input(),
                &context(),
            )
            .await
            .err()
            .unwrap();
        assert_eq!(error.kind(), expected, "{plugin_id}/{version}/{installed}");
        assert!(fixture.data.lock().unwrap().saves.is_empty());
        assert_eq!(fixture.next_prepared.load(Ordering::Relaxed), 1);
    }
}

#[tokio::test]
async fn rollback_keeps_the_original_snapshot_fence_during_artifact_lookup() {
    let fixture = LifecycleFixture::new(MigrationBehavior::Succeed);
    fixture.data.lock().unwrap().change_during_artifact_read = true;
    let error = service(fixture.clone(), Arc::new(Published::default()))
        .rollback_instance(
            &fixture.snapshot().instances[0].id,
            rollback_input(),
            &context(),
        )
        .await
        .err()
        .unwrap();
    assert_eq!(error.kind(), AdminErrorKind::Conflict);
    let data = fixture.data.lock().unwrap();
    assert_eq!(data.snapshot.instances[0].name, "concurrent edit");
    assert_eq!(data.snapshot.instances[0].artifact_sha256, OLD_ARTIFACT);
    assert!(data.saves.is_empty());
}

#[tokio::test]
async fn rollback_migration_failure_restores_the_previous_version_without_replaying() {
    let fixture = LifecycleFixture::new(MigrationBehavior::Fail);
    let error = service(fixture.clone(), Arc::new(Published::default()))
        .rollback_instance(
            &fixture.snapshot().instances[0].id,
            rollback_input(),
            &context(),
        )
        .await
        .err()
        .unwrap();
    assert_eq!(error.kind(), AdminErrorKind::Invalid);
    let data = fixture.data.lock().unwrap();
    assert_eq!(data.snapshot.instances[0].artifact_sha256, OLD_ARTIFACT);
    assert!(data.snapshot.instances[0].enabled);
    assert_eq!(data.aborted, 1);
    assert!(
        data.saves
            .iter()
            .all(|saved| saved.artifact_sha256 == OLD_ARTIFACT)
    );
}

#[tokio::test]
async fn rollback_of_a_disabled_instance_never_enables_it() {
    let fixture = LifecycleFixture::new(MigrationBehavior::Succeed);
    fixture.data.lock().unwrap().snapshot.instances[0].enabled = false;
    let result = service(fixture.clone(), Arc::new(Published::default()))
        .rollback_instance(
            &fixture.snapshot().instances[0].id,
            rollback_input(),
            &context(),
        )
        .await
        .unwrap();
    assert_eq!(result.instance.artifact_sha256, NEW_ARTIFACT);
    assert!(!result.instance.enabled);
    let data = fixture.data.lock().unwrap();
    assert_eq!(data.quiesced, 1);
    assert!(data.saves.iter().all(|saved| !saved.enabled));
}

#[tokio::test]
async fn rollback_plan_is_read_only_and_orders_only_earlier_versions_of_the_same_plugin() {
    let fixture = LifecycleFixture::new(MigrationBehavior::Succeed);
    {
        let mut data = fixture.data.lock().unwrap();
        data.artifacts.extend([
            artifact(&"c".repeat(64), "test.lifecycle", "2.0.0-rc.2"),
            artifact(&"d".repeat(64), "test.lifecycle", "2.0.0-rc.10"),
            artifact(&"e".repeat(64), "test.lifecycle", "2.0.0+another-build"),
            artifact(&"f".repeat(64), "test.other-plugin", "0.1.0"),
        ]);
        let saved = data.history[NEW_ARTIFACT].clone();
        data.history.insert("c".repeat(64), saved.clone());
        data.history.insert("d".repeat(64), saved);
        data.snapshot.instances[0]
            .secrets
            .insert("token".into(), "fixture-secret".into());
    }
    let plan = service(fixture.clone(), Arc::new(Published::default()))
        .rollback_plan(&fixture.snapshot().instances[0].id)
        .await
        .unwrap();
    assert_eq!(plan.instance_revision, 10);
    assert_eq!(plan.current_version, "2.0.0");
    assert_eq!(
        plan.targets
            .iter()
            .map(|target| target.version.as_str())
            .collect::<Vec<_>>(),
        ["2.0.0-rc.10", "2.0.0-rc.2", "1.0.0"],
    );
    let public = serde_json::to_string(&plan).unwrap();
    assert!(!public.contains("fixture-secret"));
    assert!(!public.contains("token"));
    assert!(fixture.data.lock().unwrap().saves.is_empty());
    assert_eq!(fixture.next_prepared.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn rollback_plan_excludes_unaccepted_older_artifacts() {
    let fixture = LifecycleFixture::new(MigrationBehavior::Succeed);
    let digest = "c".repeat(64);
    let mut pending = artifact(&digest, "test.lifecycle", "1.5.0");
    pending.accepted_at = None;
    fixture.data.lock().unwrap().artifacts.push(pending);

    let plan = service(fixture.clone(), Arc::new(Published::default()))
        .rollback_plan(&fixture.snapshot().instances[0].id)
        .await
        .unwrap();

    assert!(
        plan.targets
            .iter()
            .all(|target| target.artifact_sha256 != digest)
    );
}

#[tokio::test]
async fn enabling_another_instance_requires_an_explicit_replacement() {
    let fixture = LifecycleFixture::new(MigrationBehavior::Succeed);
    let error = service(fixture.clone(), Arc::new(Published::default()))
        .configure_instance(None, input(), &context())
        .await
        .err()
        .unwrap();
    assert_eq!(error.kind(), AdminErrorKind::Conflict);
    assert!(fixture.data.lock().unwrap().saves.is_empty());
    assert!(fixture.snapshot().instances[0].enabled);
}

#[tokio::test]
async fn version_plan_keeps_explicit_values_adds_defaults_and_remaps_bindings_without_writing() {
    let fixture = LifecycleFixture::new(MigrationBehavior::Succeed);
    {
        let mut data = fixture.data.lock().unwrap();
        data.history.clear();
        data.artifacts[1].metadata.configuration_schema = json!({
            "type":"object", "default":{"fromRoot":42}, "properties": {
                "label":{"type":"string","default":"default"},
                "nested":{"type":"object","properties":{"added":{"default":true},"kept":{"default":100}}},
                "proxy":{"type":"object","required":["url"],"properties":{"timeout":{"default":30}}},
                "token":{"type":"string","default":"never-copy-secret"}
            }
        });
        data.artifacts[1].metadata.secret_fields = vec!["token".into()];
        data.artifacts[1]
            .metadata
            .contributes
            .get_mut("middleware")
            .unwrap()
            .id = "renamed.middleware".into();
        data.snapshot.instances[0].configuration =
            json!({"label":"mine","nested":{"kept":0},"obsolete":"keep-for-validation"});
        data.snapshot.instances[0]
            .secrets
            .insert("token".into(), "private-value".into());
        data.snapshot.instances[0].bindings = vec![PluginCapabilityBinding {
            contribution: "test.lifecycle.middleware".into(),
            stage: "request".into(),
            order: 3,
            failure_policy: PluginFailurePolicy::Reject,
            client_key_ids: vec![],
            account_group_ids: vec![],
            provider_ids: vec![],
            models: vec!["test-model".into()],
            event: None,
            identity_bindings: vec![],
        }];
    }
    let before = fixture.snapshot();
    let plan = service(fixture.clone(), Arc::new(Published::default()))
        .version_plan(&before.instances[0].id, NEW_ARTIFACT)
        .await
        .unwrap();
    assert!(!plan.restored);
    assert_eq!(
        plan.configuration,
        json!({"label":"mine","nested":{"kept":0,"added":true},"obsolete":"keep-for-validation","fromRoot":42})
    );
    assert_eq!(plan.bindings[0].contribution, "renamed.middleware");
    assert_eq!(plan.bindings[0].models, ["test-model"]);
    assert_eq!(plan.secret_fields, ["token"]);
    let public = serde_json::to_string(&plan).unwrap();
    assert!(!public.contains("private-value"));
    assert!(!public.contains("never-copy-secret"));
    assert_eq!(fixture.snapshot().config_revision, before.config_revision);
    assert!(fixture.data.lock().unwrap().saves.is_empty());
}

#[tokio::test]
async fn version_switch_preparation_failure_preserves_current_and_saved_settings() {
    let fixture = LifecycleFixture::new(MigrationBehavior::Succeed);
    fixture.data.lock().unwrap().fail_preparation = true;
    let before = fixture.snapshot();
    let result = service(fixture.clone(), Arc::new(Published::default()))
        .switch_instance_version(&before.instances[0].id, rollback_input(), &context())
        .await;
    assert!(result.is_err());
    assert_eq!(fixture.snapshot().config_revision, before.config_revision);
    assert_eq!(
        fixture.snapshot().instances[0].artifact_sha256,
        OLD_ARTIFACT
    );
    let data = fixture.data.lock().unwrap();
    assert!(data.saves.is_empty());
    assert_eq!(
        data.history[NEW_ARTIFACT].configuration,
        json!({"oldVersion":true})
    );
}

#[tokio::test]
async fn rollback_requires_a_saved_configuration_instead_of_reusing_incompatible_current_settings()
{
    let fixture = LifecycleFixture::new(MigrationBehavior::Succeed);
    fixture.data.lock().unwrap().history.clear();
    let service = service(fixture.clone(), Arc::new(Published::default()));
    let id = fixture.snapshot().instances[0].id.clone();
    assert!(service.rollback_plan(&id).await.unwrap().targets.is_empty());
    let error = service
        .rollback_instance(&id, rollback_input(), &context())
        .await
        .err()
        .unwrap();
    assert_eq!(error.kind(), AdminErrorKind::Invalid);
    assert!(fixture.data.lock().unwrap().saves.is_empty());
}

#[tokio::test]
async fn switching_a_disabled_plugin_also_requires_complete_target_settings() {
    let fixture = LifecycleFixture::new(MigrationBehavior::Succeed);
    {
        let mut data = fixture.data.lock().unwrap();
        data.configuration_ready = false;
        data.snapshot.instances[0].enabled = false;
    }
    let before = fixture.snapshot();
    let error = service(fixture.clone(), Arc::new(Published::default()))
        .switch_instance_version(&before.instances[0].id, rollback_input(), &context())
        .await
        .err()
        .unwrap();
    assert_eq!(error.kind(), AdminErrorKind::Invalid);
    assert_eq!(fixture.snapshot().config_revision, before.config_revision);
    assert!(fixture.data.lock().unwrap().saves.is_empty());
}

#[tokio::test]
async fn switching_versions_uses_saved_settings_and_rejects_stale_retry() {
    use secrecy::ExposeSecret as _;
    let fixture = LifecycleFixture::new(MigrationBehavior::Succeed);
    let service = service(fixture.clone(), Arc::new(Published::default()));
    let id = fixture.snapshot().instances[0].id.clone();
    let result = service
        .switch_instance_version(&id, rollback_input(), &context())
        .await
        .unwrap();
    assert_eq!(result.instance.artifact_sha256, NEW_ARTIFACT);
    assert_eq!(result.instance.configuration, json!({"oldVersion":true}));
    assert_eq!(
        result.instance.secrets["token"].expose_secret(),
        "old-version-secret"
    );
    assert!(result.instance.enabled);
    let revision = fixture.snapshot().config_revision;
    let error = service
        .switch_instance_version(&id, rollback_input(), &context())
        .await
        .err()
        .unwrap();
    assert_eq!(error.kind(), AdminErrorKind::Conflict);
    assert_eq!(fixture.snapshot().config_revision, revision);
}

#[tokio::test]
async fn version_plan_preserves_observer_event_scopes_and_disabled_subscriptions() {
    for include_websocket in [false, true] {
        let fixture = LifecycleFixture::new(MigrationBehavior::Succeed);
        {
            let mut data = fixture.data.lock().unwrap();
            data.history.clear();
            for (index, artifact) in data.artifacts.iter_mut().enumerate() {
                artifact.metadata.contributes.clear();
                artifact.metadata.contributes.insert(
                    "observer".into(),
                    PluginContribution {
                        omit_body_at: Default::default(),
                        http_paths: Default::default(),
                        websocket_error_codes: Default::default(),
                        id: format!("observer-{index}"),
                        version: 1,
                        stages: vec!["observation".into()],
                        input_formats: vec![],
                        output_formats: vec![],
                    },
                );
            }
            data.snapshot.instances[0].bindings = ["request_completed", "websocket_response"]
                .into_iter()
                .take(if include_websocket { 2 } else { 1 })
                .map(|event| PluginCapabilityBinding {
                    contribution: "observer-0".into(),
                    stage: "observation".into(),
                    event: Some(event.into()),
                    order: 7,
                    failure_policy: PluginFailurePolicy::Observe,
                    client_key_ids: vec![],
                    account_group_ids: vec![],
                    provider_ids: vec![],
                    models: vec![format!("model-{event}")],
                    identity_bindings: vec![],
                })
                .collect();
        }
        let before = fixture.snapshot();
        let plan = service(fixture.clone(), Arc::new(Published::default()))
            .version_plan(&before.instances[0].id, NEW_ARTIFACT)
            .await
            .unwrap();
        assert_eq!(plan.bindings.len(), before.instances[0].bindings.len());
        for (binding, previous) in plan.bindings.iter().zip(&before.instances[0].bindings) {
            assert_eq!(binding.contribution, "observer-1");
            assert_eq!(binding.event, previous.event);
            assert_eq!(binding.models, previous.models);
            assert_eq!(binding.order, previous.order);
        }
        assert!(fixture.data.lock().unwrap().saves.is_empty());
    }
}

#[tokio::test]
async fn malformed_disabled_plugin_has_load_error_and_cannot_be_enabled() {
    let fixture = LifecycleFixture::new(MigrationBehavior::Succeed);
    {
        let mut data = fixture.data.lock().unwrap();
        data.snapshot.instances[0].enabled = false;
        data.inspection_error = Some(AdminErrorKind::Invalid);
    }
    let service = service(fixture.clone(), Arc::new(Published::default()));
    let view = service.instances().await.unwrap().remove(0);
    assert!(view.compatibility_warning.is_none());
    assert!(view.load_error.is_some());
    assert_ne!(view.load_error.as_deref(), Some("插件包无法解析"));
    assert!(view.api_deprecations.is_empty());
    assert!(!view.instance.enabled);
    let mut request = input();
    request.artifact_sha256 = OLD_ARTIFACT.into();
    let error = service
        .configure_instance(Some(&view.instance.id), request, &context())
        .await
        .err()
        .unwrap();
    assert_eq!(error.kind(), AdminErrorKind::Invalid);
    assert_eq!(
        error.problem().type_uri,
        "/problems/plugin/package-unloadable"
    );
    assert!(fixture.data.lock().unwrap().saves.is_empty());
    assert_eq!(
        fixture.data.lock().unwrap().archive_reads,
        1,
        "固定摘要的静态检查结论可复用"
    );
    service.instances().await.unwrap();
    assert_eq!(fixture.data.lock().unwrap().archive_reads, 1);
}

#[tokio::test]
async fn deprecated_contract_warning_preserves_enabled_configuration_and_readiness() {
    let fixture = LifecycleFixture::new(MigrationBehavior::Succeed);
    fixture.data.lock().unwrap().artifacts[0]
        .metadata
        .contributes
        .get_mut("middleware")
        .unwrap()
        .version = 3;
    let before = fixture.snapshot();
    let service = service(fixture.clone(), Arc::new(Published::default()));
    let view = service.instances().await.unwrap().remove(0);
    assert!(view.instance.enabled);
    assert!(!view.configuration_required);
    assert!(view.compatibility_warning.is_none());
    assert_eq!(view.api_deprecations.len(), 1);
    assert_eq!(view.api_deprecations[0].remaining_releases, 7);
    assert_eq!(fixture.snapshot().config_revision, before.config_revision);
    assert!(fixture.data.lock().unwrap().saves.is_empty());
}

#[tokio::test]
async fn transient_compatibility_check_failure_can_be_retried() {
    let fixture = LifecycleFixture::new(MigrationBehavior::Succeed);
    fixture.data.lock().unwrap().inspection_error = Some(AdminErrorKind::Unavailable);
    let service = service(fixture.clone(), Arc::new(Published::default()));
    assert!(service.instances().await.is_err());
    fixture.data.lock().unwrap().inspection_error = None;
    assert!(
        service.instances().await.unwrap()[0]
            .compatibility_warning
            .is_none()
    );
    assert_eq!(fixture.data.lock().unwrap().archive_reads, 2);
}

#[tokio::test]
async fn incompatible_start_requires_confirmation_and_preserves_the_warning() {
    let fixture = LifecycleFixture::new(MigrationBehavior::Succeed);
    {
        let mut data = fixture.data.lock().unwrap();
        data.snapshot.instances[0].enabled = false;
        data.compatibility_warning = Some("middleware v2 未声明兼容".into());
    }
    let service = service(fixture.clone(), Arc::new(Published::default()));
    let view = service.instances().await.unwrap().remove(0);
    assert!(view.compatibility_warning.is_some());
    assert!(view.load_error.is_none());
    let mut request = input();
    request.artifact_sha256 = OLD_ARTIFACT.into();
    let error = service
        .configure_instance(Some(&view.instance.id), request, &context())
        .await
        .err()
        .unwrap();
    assert_eq!(error.kind(), AdminErrorKind::Conflict);
    assert_eq!(
        error.problem().type_uri,
        "/problems/plugin/confirmation-required"
    );
    assert!(fixture.data.lock().unwrap().saves.is_empty());
    assert!(fixture.data.lock().unwrap().prepared_snapshots.is_empty());
    let plan = service
        .version_plan(&view.instance.id, OLD_ARTIFACT)
        .await
        .unwrap();
    let mut request = input();
    request.artifact_sha256 = OLD_ARTIFACT.into();
    request.compatibility_confirmation = plan.compatibility_confirmation;
    let result = service
        .configure_instance(Some(&view.instance.id), request, &context())
        .await
        .unwrap();
    assert!(result.instance.enabled);
    let view = service.instances().await.unwrap().remove(0);
    assert!(view.instance.enabled);
    assert!(view.compatibility_warning.is_some());
    assert!(view.load_error.is_none());
}

#[tokio::test]
async fn incompatible_start_rejects_stale_confirmations_and_unloadable_packages() {
    for mismatch in ["host", "instance", "revision", "artifact", "unloadable"] {
        let fixture = LifecycleFixture::new(MigrationBehavior::Succeed);
        {
            let mut data = fixture.data.lock().unwrap();
            data.snapshot.instances[0].enabled = false;
            data.compatibility_warning = Some("middleware v2 未声明兼容".into());
            if mismatch == "unloadable" {
                data.inspection_error = Some(AdminErrorKind::Invalid);
            }
        }
        let service = service(fixture.clone(), Arc::new(Published::default()));
        let previous = fixture.data.lock().unwrap().snapshot.instances[0].clone();
        let mut confirmation =
            gateway_admin::model::plugins::instances::PluginCompatibilityConfirmation {
                host_fingerprint: "test-host".into(),
                instance_id: previous.id.clone(),
                instance_revision: previous.revision.get(),
                artifact_sha256: OLD_ARTIFACT.into(),
            };
        match mismatch {
            "host" => confirmation.host_fingerprint = "another-host".into(),
            "instance" => confirmation.instance_id = "another-instance".into(),
            "revision" => confirmation.instance_revision += 1,
            "artifact" => confirmation.artifact_sha256 = NEW_ARTIFACT.into(),
            _ => {}
        }
        let mut request = input();
        request.artifact_sha256 = OLD_ARTIFACT.into();
        request.compatibility_confirmation = Some(confirmation);
        let error = service
            .configure_instance(Some(&previous.id), request, &context())
            .await
            .err()
            .unwrap();
        assert_eq!(
            error.kind(),
            if mismatch == "unloadable" {
                AdminErrorKind::Invalid
            } else {
                AdminErrorKind::Conflict
            }
        );
        let data = fixture.data.lock().unwrap();
        assert!(data.saves.is_empty(), "{mismatch}");
        assert!(data.prepared_snapshots.is_empty(), "{mismatch}");
        assert!(!data.snapshot.instances[0].enabled);
    }
}

#[tokio::test]
async fn catalog_paginates_plugins_after_search_and_status_and_preserves_active_version() {
    use gateway_admin::model::{PageSize, plugins::catalog::PluginCatalogStatus as Status};
    let fixture = LifecycleFixture::new(MigrationBehavior::Succeed);
    {
        let mut data = fixture.data.lock().unwrap();
        let mut other = artifact(&"c".repeat(64), "test.other", "1.0.0");
        other.accepted_at = None;
        data.artifacts.push(other);
        data.artifacts
            .push(artifact(&"d".repeat(64), "test.third", "1.0.0"));
        for (offset, item) in data.artifacts.iter_mut().enumerate() {
            item.installed_at += chrono::Duration::seconds(offset as i64);
        }
    }
    let service = service(fixture.clone(), Arc::new(Published::default()));
    let size = PageSize::new(1).unwrap();
    let page = service.catalog(1, size, "", None).await.unwrap();
    assert_eq!(page.total, 3);
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.pending_count, 1);
    assert!(page.items[0].status == Status::Unconfigured);
    assert_eq!(fixture.data.lock().unwrap().archive_reads, 0);
    let second = service.catalog(2, size, " TEST. ", None).await.unwrap();
    assert!(second.items[0].status == Status::Unaccepted);
    let page = service
        .catalog(1, size, "lIfEcYcLe", Some(Status::Unknown))
        .await
        .unwrap();
    assert_eq!(page.total, 1);
    assert_eq!(page.items[0].version_count, 2);
    assert_eq!(page.items[0].metadata.sha256, OLD_ARTIFACT);
    assert_eq!(
        page.items[0].current.as_ref().unwrap().instance.name,
        "previous"
    );
    assert_eq!(
        service
            .catalog(1, size, "other", Some(Status::Unknown))
            .await
            .unwrap()
            .total,
        0
    );
}

#[tokio::test]
async fn runtime_poll_uses_instance_diagnostics_without_reading_artifacts() {
    let fixture = LifecycleFixture::new(MigrationBehavior::Succeed);
    let service = service(fixture.clone(), Arc::new(Published::default()));
    let runtime = service.runtime().await.unwrap();
    assert_eq!(runtime.config_revision, 10);
    assert_eq!(runtime.pending_count, 1);
    assert_eq!(runtime.instances.len(), 1);
    assert_eq!(
        runtime.instances.values().next().unwrap().status,
        PluginInstanceRuntimeStatus::Unknown
    );
    let data = fixture.data.lock().unwrap();
    assert_eq!(data.artifact_reads, 0);
    assert_eq!(data.archive_reads, 0);
}
