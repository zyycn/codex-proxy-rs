//! 插件状态的激活、迁移与实例排空，事务事实由状态端口提交

use super::PluginRuntime;
use async_trait::async_trait;
use gateway_admin::model::{
    AdminError, Revision,
    plugins::{
        instances::PluginInstance,
        state::{
            ApplyPluginStateMigration, PluginStateMigrationAction, PluginStateMigrationChange,
            PluginStateTransition,
        },
    },
    problem::RuntimeError,
};
use gateway_core::routing::extensions::ExtensionSetReference;
use gateway_plugin_sdk::{
    Stage,
    call::host::{
        StateMigrationChange, StateMigrationRecord, StateMigrationRequest, StateMigrationResult,
    },
};

const MAXIMUM_MIGRATION_BATCHES: usize = 200;

impl PluginRuntime {
    async fn run_state_migration(
        &self,
        prepared: &ExtensionSetReference,
        transition: PluginStateTransition,
    ) -> Result<(), AdminError> {
        let set = self.generations.resolve(prepared).await?;
        let instance = set
            .sessions
            .iter()
            .find(|instance| {
                instance.instance_id == transition.instance_id
                    && instance.artifact_sha256 == transition.artifact_sha256
            })
            .ok_or(RuntimeError::CandidateExpired)?;
        for namespace in &transition.namespaces {
            let mut batches = 0usize;
            loop {
                batches += 1;
                if batches > MAXIMUM_MIGRATION_BATCHES {
                    return Err(RuntimeError::MigrationBatchLimit {
                        limit: MAXIMUM_MIGRATION_BATCHES,
                    }
                    .into());
                }
                let batch = self
                    .state
                    .migration_batch(&transition.id, &namespace.namespace, 64)
                    .await?;
                let expected_keys = batch
                    .records
                    .iter()
                    .map(|record| record.key.clone())
                    .collect::<Vec<_>>();
                if batch.records.is_empty() {
                    self.state
                        .apply_migration_batch(ApplyPluginStateMigration {
                            transition_id: transition.id.clone(),
                            namespace: namespace.namespace.clone(),
                            cursor: batch.cursor,
                            expected_keys,
                            changes: Vec::new(),
                        })
                        .await?;
                    break;
                }
                let request = StateMigrationRequest {
                    namespace: namespace.namespace.clone(),
                    from_schema_version: namespace.from_schema_version,
                    to_schema_version: namespace.to_schema_version,
                    records: batch
                        .records
                        .iter()
                        .map(|record| StateMigrationRecord {
                            key: record.key.clone(),
                            value: record.value.clone(),
                            version: record.version,
                        })
                        .collect(),
                };
                let reply = instance
                    .session
                    .call(
                        gateway_plugin_sdk::client::methods::STATE_MIGRATE.name(),
                        instance.session.context(
                            Stage::Configuration,
                            instance.session.budget(Stage::Configuration),
                        ),
                        serde_json::json!({}),
                        serde_json::to_vec(&request)
                            .map_err(|_| AdminError::internal("状态迁移批次无法编码"))?,
                    )
                    .await
                    .map_err(|_| RuntimeError::MigrationCallFailed)?;
                if reply.result != serde_json::json!({}) {
                    return Err(RuntimeError::InvalidMigrationResult.into());
                }
                let result: StateMigrationResult = serde_json::from_slice(&reply.payload)
                    .map_err(|_| RuntimeError::InvalidMigrationResult)?;
                if result.changes.len() != batch.records.len()
                    || result
                        .changes
                        .iter()
                        .zip(&expected_keys)
                        .any(|(change, expected)| change.key() != expected)
                {
                    return Err(RuntimeError::MigrationBatchMismatch.into());
                }
                let mut changes = Vec::with_capacity(result.changes.len());
                for (change, source) in result.changes.into_iter().zip(&batch.records) {
                    let (key, action) = match change {
                        StateMigrationChange::Keep { key } => {
                            instance
                                .private_state
                                .validate_value(&namespace.namespace, &source.value)?;
                            (key, PluginStateMigrationAction::Keep)
                        }
                        StateMigrationChange::Replace { key, value } => {
                            instance
                                .private_state
                                .validate_value(&namespace.namespace, &value)?;
                            (key, PluginStateMigrationAction::Replace(value))
                        }
                        StateMigrationChange::Delete { key } => {
                            (key, PluginStateMigrationAction::Delete)
                        }
                    };
                    changes.push(PluginStateMigrationChange { key, action });
                }
                self.state
                    .apply_migration_batch(ApplyPluginStateMigration {
                        transition_id: transition.id.clone(),
                        namespace: namespace.namespace.clone(),
                        cursor: batch.cursor,
                        expected_keys,
                        changes,
                    })
                    .await?;
            }
        }
        Ok(())
    }
}
#[async_trait]
impl gateway_admin::ports::plugins::PluginStateLifecycle for PluginRuntime {
    async fn activate_state(
        &self,
        prepared: &ExtensionSetReference,
        instance: &PluginInstance,
    ) -> Result<(), AdminError> {
        if !instance.enabled {
            return Ok(());
        }
        let set = self.generations.resolve(prepared).await?;
        let prepared = set
            .sessions
            .iter()
            .find(|prepared| {
                prepared.instance_id == instance.id
                    && prepared.artifact_sha256 == instance.artifact_sha256
            })
            .ok_or(RuntimeError::CandidateExpired)?;
        let owner = self
            .state
            .load_owner(prepared.private_state.owner_request(instance))
            .await?
            .ok_or(RuntimeError::MissingStateFence)?;
        prepared.private_state.activate(owner);
        Ok(())
    }

    async fn quiesce_instance(&self, instance_id: &str, artifact_sha256: &str, revision: Revision) {
        self.generations
            .quiesce_instance(instance_id, artifact_sha256, revision)
            .await;
    }

    async fn migrate_state(
        &self,
        prepared: &ExtensionSetReference,
        transition: PluginStateTransition,
    ) -> Result<(), AdminError> {
        tokio::select! {
            biased;
            () = self.generations.shutting_down.cancelled() => Err(RuntimeError::ShuttingDown.into()),
            result = self.run_state_migration(prepared, transition) => result,
        }
    }
}
