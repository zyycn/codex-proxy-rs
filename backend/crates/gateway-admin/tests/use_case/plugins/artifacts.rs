//! 插件制品安装、接受、默认实例与发布行为的用例测试

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use futures::future::BoxFuture;
use gateway_admin::{
    PluginDistributionPorts, PluginsService,
    model::{
        AdminError, MutationActor, MutationContext, Revision,
        plugins::{
            InspectedPluginArtifact, InstalledPluginArtifact, PluginArtifactMetadata,
            PluginArtifactMutation, PluginContribution, PluginSource,
            distribution::{PluginSourceBinding, SourceCredential, SourceCredentialInfo},
            instances::{PluginInstance, PluginInstanceMutation, PluginInstanceSnapshot},
            state::PluginStateConfiguration,
        },
    },
    ports::{
        plugins::{PluginPreparation, PluginStore},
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

const DIGEST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

struct FixtureData {
    artifact: InstalledPluginArtifact,
    previous: Option<InstalledPluginArtifact>,
    readiness_checks: usize,
    snapshot: PluginInstanceSnapshot,
    saves: usize,
    compatibility_warning: Option<String>,
    publications: Vec<u64>,
}

struct Fixture {
    data: Mutex<FixtureData>,
}

impl Fixture {
    fn new(metadata: PluginArtifactMetadata, existing: Option<PluginInstance>) -> Arc<Self> {
        Arc::new(Self {
            data: Mutex::new(FixtureData {
                artifact: InstalledPluginArtifact {
                    metadata,
                    source: PluginSource::Upload,
                    installed_at: chrono::Utc::now(),
                    accepted_at: None,
                },
                previous: None,
                readiness_checks: 0,
                snapshot: PluginInstanceSnapshot {
                    config_revision: revision(1),
                    instances: existing.into_iter().collect(),
                },
                saves: 0,
                compatibility_warning: None,
                publications: Vec::new(),
            }),
        })
    }

    fn service(self: &Arc<Self>) -> PluginsService {
        let unused = Arc::new(TestPluginPorts);
        PluginsService::new(
            self.clone(),
            self.clone(),
            PluginDistributionPorts::new(unused.clone(), unused.clone()),
            self.clone(),
            self.clone(),
            RuntimeSnapshotHandle::default(),
            unused,
        )
    }
}

impl SnapshotControl for Fixture {
    fn publish_committed(&self, revision: ConfigRevision) -> BoxFuture<'_, ()> {
        self.data.lock().unwrap().publications.push(revision.get());
        Box::pin(async {})
    }
}

#[async_trait]
impl gateway_admin::ports::plugins::PluginPackageInspector for Fixture {
    async fn compatibility_warning(
        &self,
        _: Arc<[u8]>,
        _: String,
    ) -> Result<Option<String>, AdminError> {
        Ok(self.data.lock().unwrap().compatibility_warning.clone())
    }

    async fn inspect(
        &self,
        archive: Arc<[u8]>,
        _: Option<String>,
    ) -> Result<InspectedPluginArtifact, AdminError> {
        Ok(InspectedPluginArtifact {
            metadata: self.data.lock().unwrap().artifact.metadata.clone(),
            archive,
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
impl gateway_admin::ports::plugins::PluginRuntimeDiagnostics for Fixture {
    async fn runtime_diagnostics(
        &self,
        _: &gateway_admin::model::plugins::instances::PluginInstanceSnapshot,
        _: Option<u64>,
        _: Option<&gateway_core::routing::extensions::ExtensionSetReference>,
    ) -> Option<
        std::collections::BTreeMap<
            String,
            gateway_admin::model::plugins::instances::PluginInstanceRuntime,
        >,
    > {
        None
    }
}

#[async_trait]
impl gateway_admin::ports::plugins::PluginStateLifecycle for Fixture {
    async fn activate_state(
        &self,
        _: &gateway_core::routing::extensions::ExtensionSetReference,
        _: &gateway_admin::model::plugins::instances::PluginInstance,
    ) -> Result<(), AdminError> {
        Ok(())
    }
    async fn quiesce_instance(&self, _: &str, _: &str, _: gateway_admin::model::Revision) {
        panic!("unexpected instance drain")
    }
    async fn migrate_state(
        &self,
        _: &gateway_core::routing::extensions::ExtensionSetReference,
        _: gateway_admin::model::plugins::state::PluginStateTransition,
    ) -> Result<(), AdminError> {
        panic!("unexpected state migration")
    }
}

#[async_trait]
impl PluginPreparation for Fixture {
    fn configuration_change(
        &self,
        digest: &str,
    ) -> Box<dyn gateway_admin::ports::plugins::PluginConfigurationChange + '_> {
        Box::new(super::TestConfigurationChange(self, digest.to_owned()))
    }

    async fn configuration_ready(
        &self,
        instance: PluginInstance,
        _: &gateway_admin::model::plugins::PluginArtifactMetadata,
    ) -> Result<bool, AdminError> {
        self.data.lock().unwrap().readiness_checks += 1;
        Ok(instance
            .configuration
            .get("requiredName")
            .is_some_and(serde_json::Value::is_string))
    }

    async fn validate(&self, _: PluginInstance) -> Result<PluginStateConfiguration, AdminError> {
        Ok(PluginStateConfiguration {
            namespaces: Vec::new(),
        })
    }

    async fn prepare(
        &self,
        _: PluginInstanceSnapshot,
    ) -> Result<ExtensionSetReference, AdminError> {
        Ok(ExtensionSetReference::new(
            ExtensionSetId::new("install-fixture".into()).unwrap(),
            Arc::new(Lease),
        ))
    }
}

#[async_trait]
impl PluginStore for Fixture {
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
        Ok(self.data.lock().unwrap().snapshot.clone())
    }

    async fn save_instance(
        &self,
        mut instance: PluginInstance,
        expected_revision: Revision,
        _: &MutationContext,
    ) -> AdminStoreResult<PluginInstanceMutation> {
        let mut data = self.data.lock().unwrap();
        if data.snapshot.config_revision != expected_revision {
            return Err(store_error(AdminStoreErrorKind::Conflict));
        }
        let next = revision(expected_revision.get() + 1);
        instance.revision = next;
        data.snapshot.config_revision = next;
        data.snapshot
            .instances
            .retain(|current| current.id != instance.id);
        data.snapshot.instances.push(instance.clone());
        data.saves += 1;
        Ok(PluginInstanceMutation {
            config_revision: next,
            instance,
        })
    }

    async fn delete_instance(
        &self,
        _: &str,
        _: Revision,
        _: &MutationContext,
    ) -> AdminStoreResult<Revision> {
        Err(store_error(AdminStoreErrorKind::Unavailable))
    }

    async fn list_update_sources(&self) -> AdminStoreResult<Vec<PluginSourceBinding>> {
        Ok(Vec::new())
    }

    async fn change_update_source(
        &self,
        _: PluginSourceBinding,
        _: &MutationContext,
    ) -> AdminStoreResult<Revision> {
        Err(store_error(AdminStoreErrorKind::Unavailable))
    }

    async fn list_source_credentials(&self) -> AdminStoreResult<Vec<SourceCredentialInfo>> {
        Ok(Vec::new())
    }

    async fn load_source_credential(&self, _: &str) -> AdminStoreResult<SourceCredential> {
        Err(store_error(AdminStoreErrorKind::Unavailable))
    }

    async fn save_source_credential(
        &self,
        _: SourceCredential,
        _: &MutationContext,
    ) -> AdminStoreResult<Revision> {
        Err(store_error(AdminStoreErrorKind::Unavailable))
    }

    async fn delete_source_credential(
        &self,
        _: &str,
        _: &MutationContext,
    ) -> AdminStoreResult<Revision> {
        Err(store_error(AdminStoreErrorKind::Unavailable))
    }

    async fn load_plugin_inventory(
        &self,
        _: gateway_admin::model::plugins::catalog::PluginViewScope<'_>,
    ) -> AdminStoreResult<gateway_admin::model::plugins::catalog::PluginInventory> {
        unreachable!()
    }
    async fn query_artifacts(
        &self,
        plugin_id: Option<&str>,
        digests: Option<&[String]>,
    ) -> AdminStoreResult<Vec<InstalledPluginArtifact>> {
        let data = self.data.lock().unwrap();
        let mut artifacts = vec![data.artifact.clone()];
        artifacts.extend(data.previous.clone());

        artifacts.retain(|a| {
            plugin_id.is_none_or(|id| id == a.metadata.plugin_id)
                && digests.is_none_or(|d| d.contains(&a.metadata.sha256))
        });
        Ok(artifacts)
    }

    async fn load_artifact(&self, _: &str) -> AdminStoreResult<InspectedPluginArtifact> {
        Ok(InspectedPluginArtifact {
            metadata: self.data.lock().unwrap().artifact.metadata.clone(),
            archive: Arc::from([1_u8]),
        })
    }

    async fn install_artifact(
        &self,
        _: InspectedPluginArtifact,
        _: PluginSource,
        _: &MutationContext,
    ) -> AdminStoreResult<PluginArtifactMutation> {
        Err(store_error(AdminStoreErrorKind::Unavailable))
    }

    async fn accept_artifact(
        &self,
        digest: &str,
        _: &MutationContext,
    ) -> AdminStoreResult<PluginArtifactMutation> {
        let mut data = self.data.lock().unwrap();
        if data.artifact.metadata.sha256 != digest {
            return Err(store_error(AdminStoreErrorKind::NotFound));
        }
        if data.artifact.accepted_at.is_none() {
            data.artifact.accepted_at = Some(chrono::Utc::now());
            data.snapshot.config_revision = revision(data.snapshot.config_revision.get() + 1);
        }
        Ok(PluginArtifactMutation {
            config_revision: data.snapshot.config_revision,
            artifact: data.artifact.clone(),
        })
    }

    async fn delete_artifact(&self, _: &str, _: &MutationContext) -> AdminStoreResult<Revision> {
        Err(store_error(AdminStoreErrorKind::Unavailable))
    }
}

#[tokio::test]
async fn acceptance_creates_one_stable_default_instance_with_defaults_and_bindings() {
    use gateway_admin::model::plugins::instances::PluginFailurePolicy;
    let fixture = Fixture::new(metadata(true), None);
    let service = fixture.service();

    let first = service.accept_artifact(DIGEST, &context()).await.unwrap();
    let repeated = service.accept_artifact(DIGEST, &context()).await.unwrap();
    assert_eq!(first.default_instance_id, repeated.default_instance_id);
    assert!(!first.configuration_required);
    assert!(!repeated.configuration_required);

    let data = fixture.data.lock().unwrap();
    assert_eq!(data.saves, 1, "同一摘要重试不能复制默认实例");
    assert_eq!(data.snapshot.instances.len(), 1);
    let instance = &data.snapshot.instances[0];
    assert_eq!(
        Some(instance.id.as_str()),
        first.default_instance_id.as_deref()
    );
    assert!(instance.enabled);
    assert_eq!(instance.configuration["mode"], "safe");
    assert_eq!(instance.configuration["nested"]["limit"], 3);
    assert_eq!(instance.configuration["requiredName"], "ready");
    assert!(instance.configuration.get("token").is_none());
    assert_eq!(
        instance
            .bindings
            .iter()
            .map(|binding| (
                binding.contribution.as_str(),
                binding.stage.as_str(),
                &binding.failure_policy,
            ))
            .collect::<Vec<_>>(),
        [
            (
                "test.example.middleware",
                "request",
                &PluginFailurePolicy::Reject
            ),
            (
                "test.example.observer",
                "observation",
                &PluginFailurePolicy::Observe
            ),
            (
                "test.example.observer",
                "observation",
                &PluginFailurePolicy::Observe
            ),
            ("test.example.retry", "retry", &PluginFailurePolicy::Reject),
        ]
    );
    assert_eq!(
        instance
            .bindings
            .iter()
            .filter_map(|entry| entry.event.as_deref())
            .collect::<Vec<_>>(),
        ["request_completed", "websocket_response"]
    );
    assert!(instance.bindings.iter().all(|binding| !matches!(
        binding.contribution.as_str(),
        "test.example.auth" | "test.example.cli" | "test.example.management"
    )));
}

#[tokio::test]
async fn provider_install_registers_with_the_instance_without_a_request_binding() {
    let mut metadata = metadata(true);
    metadata.contributes = BTreeMap::from([
        (
            "provider".into(),
            contribution("test.example.provider", &["registration"]),
        ),
        (
            "management".into(),
            contribution("test.example.management", &["management"]),
        ),
    ]);
    metadata.configuration_schema["properties"]["provider_id"] = json!({"default":"p-team-a"});
    let defaults = PluginsService::configuration_defaults(&metadata);
    assert!(defaults.get("token").is_none());
    let fixture = Fixture::new(metadata, None);
    fixture
        .service()
        .accept_artifact(DIGEST, &context())
        .await
        .unwrap();
    let data = fixture.data.lock().unwrap();
    let instance = &data.snapshot.instances[0];
    assert!(instance.enabled);
    assert_eq!(instance.configuration, defaults);
    assert_eq!(instance.configuration["provider_id"], "p-team-a");
    assert!(instance.configuration.get("base_url").is_none());
    assert!(instance.bindings.is_empty());
}

#[tokio::test]
async fn nested_defaults_only_fill_explicit_or_required_objects_on_install() {
    let mut metadata = metadata(true);
    metadata.configuration_schema["required"] = json!(["requiredName", "requiredObject"]);
    let properties = &mut metadata.configuration_schema["properties"];
    properties["proxy"] = json!({
        "type":"object", "required":["url"],
        "properties":{"url":{"type":"string"},"timeout":{"default":30}}
    });
    properties["requiredObject"] = json!({
        "type":"object", "properties":{"enabled":{"default":false}}
    });
    let fixture = Fixture::new(metadata, None);
    fixture
        .service()
        .accept_artifact(DIGEST, &context())
        .await
        .unwrap();
    let data = fixture.data.lock().unwrap();
    let config = &data.snapshot.instances[0].configuration;
    assert!(config.get("proxy").is_none());
    assert_eq!(config["requiredObject"], json!({"enabled":false}));
    assert_eq!(config["nested"], json!({"limit":3}));
}

#[tokio::test]
async fn long_display_name_only_changes_the_generated_instance_name() {
    let mut metadata = metadata(true);
    metadata.display_name = "名".repeat(43);
    let fixture = Fixture::new(metadata.clone(), None);
    fixture
        .service()
        .accept_artifact(DIGEST, &context())
        .await
        .unwrap();
    let data = fixture.data.lock().unwrap();
    assert_eq!(data.snapshot.instances[0].name, metadata.plugin_id);
    assert_eq!(data.artifact.metadata.display_name, metadata.display_name);
}

#[tokio::test]
async fn accepting_another_version_skips_the_unused_default_configuration() {
    let fixture = Fixture::new(metadata(true), None);
    let service = fixture.service();
    service.accept_artifact(DIGEST, &context()).await.unwrap();
    let digest = "b".repeat(64);
    let checks = {
        let mut data = fixture.data.lock().unwrap();
        data.previous = Some(data.artifact.clone());
        data.artifact.metadata.sha256 = digest.clone();
        data.artifact.metadata.version = "2.0.0".into();
        data.artifact.metadata.configuration_schema = json!({"type":"object","minProperties":1});
        data.artifact.accepted_at = None;
        data.readiness_checks
    };
    let result = service.accept_artifact(&digest, &context()).await.unwrap();
    assert_eq!(result.default_instance_id, None);
    let data = fixture.data.lock().unwrap();
    assert_eq!(data.readiness_checks, checks);
    assert_eq!(data.saves, 1);
    assert_eq!(data.snapshot.instances[0].artifact_sha256, DIGEST);
}

#[tokio::test]
async fn missing_required_configuration_creates_a_disabled_pending_instance() {
    let fixture = Fixture::new(metadata(false), None);
    let result = fixture
        .service()
        .accept_artifact(DIGEST, &context())
        .await
        .unwrap();
    assert!(result.configuration_required);
    assert!(result.default_instance_id.is_some());
    let data = fixture.data.lock().unwrap();
    assert_eq!(data.snapshot.instances.len(), 1);
    assert!(!data.snapshot.instances[0].enabled);
}

#[tokio::test]
async fn existing_plugin_instance_prevents_an_extra_default_instance() {
    let metadata = metadata(true);
    let existing = PluginInstance {
        id: uuid::Uuid::now_v7().to_string(),
        name: "Existing".into(),
        artifact_sha256: metadata.sha256.clone(),
        enabled: false,
        trusted_process: false,
        configuration: json!({}),
        secrets: BTreeMap::new(),

        bindings: Vec::new(),
        revision: revision(1),
    };
    let fixture = Fixture::new(metadata, Some(existing));
    let result = fixture
        .service()
        .accept_artifact(DIGEST, &context())
        .await
        .unwrap();
    assert_eq!(result.default_instance_id, None);
    let data = fixture.data.lock().unwrap();
    assert_eq!(data.saves, 0);
    assert_eq!(data.readiness_checks, 0);
    assert_eq!(data.snapshot.instances.len(), 1);
}

fn metadata(with_required_default: bool) -> PluginArtifactMetadata {
    let required_name = if with_required_default {
        json!({"type":"string","default":"ready"})
    } else {
        json!({"type":"string"})
    };
    PluginArtifactMetadata {
        plugin_id: "test.example".into(),
        version: "1.0.0".into(),
        name: "example".into(),
        display_name: "Example".into(),
        publisher: "test".into(),
        author: None,
        description: "fixture".into(),
        license: "MIT".into(),
        sha256: DIGEST.into(),
        platforms: vec!["linux-x86_64".into()],
        icon: None,
        contributes: BTreeMap::from([
            (
                "command_line".into(),
                contribution("test.example.cli", &["command"]),
            ),
            (
                "frontend_authentication".into(),
                contribution("test.example.auth", &["authentication"]),
            ),
            (
                "management".into(),
                contribution("test.example.management", &["management"]),
            ),
            (
                "middleware".into(),
                contribution("test.example.middleware", &["request"]),
            ),
            (
                "observer".into(),
                contribution("test.example.observer", &["observation"]),
            ),
            (
                "retry_policy".into(),
                contribution("test.example.retry", &["retry"]),
            ),
        ]),

        configuration_schema: json!({
            "type":"object",
            "properties": {
                "mode": {"type":"string","default":"safe"},
                "nested": {
                    "type":"object",
                    "default": {},
                    "properties": {"limit":{"type":"integer","default":3}}
                },
                "requiredName": required_name,
                "token": {"type":"string","default":"never-copy-secret"}
            },
            "required":["requiredName"]
        }),
        secret_fields: vec!["token".into()],
        state_namespaces: Vec::new(),
    }
}

fn contribution(id: &str, stages: &[&str]) -> PluginContribution {
    PluginContribution {
        omit_body_at: Default::default(),
        http_paths: Default::default(),
        websocket_error_codes: Default::default(),
        id: id.into(),
        version: 1,
        stages: stages.iter().map(|stage| (*stage).into()).collect(),
        input_formats: Vec::new(),
        output_formats: Vec::new(),
    }
}

fn revision(value: u64) -> Revision {
    Revision::new(value).unwrap()
}

fn context() -> MutationContext {
    MutationContext {
        actor: MutationActor::System,
        request_id: "install-fixture".into(),
    }
}

fn store_error(kind: AdminStoreErrorKind) -> AdminStoreError {
    AdminStoreError::new(kind, "plugin", "install fixture")
}

#[tokio::test]
async fn installing_an_incompatible_package_keeps_the_default_instance_stopped() {
    let fixture = Fixture::new(metadata(true), None);
    fixture.data.lock().unwrap().compatibility_warning = Some("宿主范围不匹配".into());
    let result = fixture
        .service()
        .accept_artifact(DIGEST, &context())
        .await
        .unwrap();
    assert!(!result.configuration_required);
    let data = fixture.data.lock().unwrap();
    assert_eq!(data.snapshot.instances.len(), 1);
    assert!(!data.snapshot.instances[0].enabled);
    assert!(!data.snapshot.instances[0].bindings.is_empty());
    assert!(data.artifact.accepted_at.is_some());
}
