//! 插件私有状态迁移的准入、开始与撤销

use std::sync::Arc;

use crate::{
    model::{
        AdminError, Revision,
        plugins::state::{PluginStateConfiguration, PluginStateTransition},
    },
    ports::plugins::PluginStateStore,
};

pub(super) struct PluginStateService {
    store: Arc<dyn PluginStateStore>,
}

impl PluginStateService {
    #[must_use]
    pub(super) fn new(store: Arc<dyn PluginStateStore>) -> Self {
        Self { store }
    }

    pub(super) async fn transition_required(
        &self,
        instance_id: &str,
        target: &PluginStateConfiguration,
    ) -> Result<bool, AdminError> {
        self.store
            .transition_required(instance_id, target)
            .await
            .map_err(Into::into)
    }

    pub(super) async fn begin_transition(
        &self,
        instance_id: &str,
        expected_instance_revision: Revision,
        artifact_sha256: &str,
        target: PluginStateConfiguration,
    ) -> Result<PluginStateTransition, AdminError> {
        self.store
            .begin_transition(
                instance_id,
                expected_instance_revision,
                artifact_sha256,
                target,
            )
            .await
            .map_err(Into::into)
    }

    pub(super) async fn abort_transition(&self, transition_id: &str) {
        if let Err(error) = self.store.abort_transition(transition_id).await {
            tracing::warn!(
                error_kind = ?error.kind(),
                "failed to discard plugin state staging generation"
            );
        }
    }
}
