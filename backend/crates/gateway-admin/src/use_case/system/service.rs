//! 系统管理用例

use std::sync::Arc;

use super::preflight::{AdminSystemUpdatePreflight, ConfirmedPluginRestart};
use async_trait::async_trait;

use crate::{
    model::{
        AdminError,
        problem::SystemError,
        system::{
            FileLogMetrics, RelayProbeResult, SystemOperationAccepted, SystemRestartPlan,
            SystemUpdateChannel, SystemUpdateCheck, SystemUpdateDetail, SystemUpdateStatus,
            SystemVersion,
        },
    },
    ports::system::{
        RelayProbe, SystemOperationError, SystemOperationErrorKind, SystemOperations,
        SystemUpdateEventStream,
    },
};

/// API 消费的系统管理服务
#[async_trait]
pub trait SystemService: Send + Sync {
    fn file_log_metrics(&self) -> Vec<FileLogMetrics>;
    async fn probe_relay(&self, target: &str) -> Result<RelayProbeResult, AdminError>;
    async fn version(&self) -> Result<SystemVersion, AdminError>;
    async fn update_detail(
        &self,
        check: SystemUpdateCheck,
        channel: Option<SystemUpdateChannel>,
    ) -> Result<SystemUpdateDetail, AdminError>;
    fn update_events(&self) -> SystemUpdateEventStream;
    async fn perform_update(
        &self,
        target_version: Option<String>,
        channel: Option<SystemUpdateChannel>,
    ) -> Result<SystemOperationAccepted, AdminError>;
    async fn update_status(&self) -> Result<SystemUpdateStatus, AdminError>;
    async fn rollback(&self) -> Result<SystemOperationAccepted, AdminError>;
    async fn restart_plan(&self) -> Result<SystemRestartPlan, AdminError>;
    async fn restart(
        &self,
        confirmation: Option<SystemRestartPlan>,
    ) -> Result<SystemOperationAccepted, AdminError>;
}

/// 保持 Host 能力窄边界的默认系统用例
pub(crate) struct DefaultSystemService {
    operations: Arc<dyn SystemOperations>,
    preflight: Arc<AdminSystemUpdatePreflight>,
    relay_probe: Option<Arc<dyn RelayProbe>>,
    probe_slot: tokio::sync::Mutex<()>,
}

impl DefaultSystemService {
    #[must_use]
    pub(crate) fn new(
        operations: Arc<dyn SystemOperations>,
        preflight: Arc<AdminSystemUpdatePreflight>,
        relay_probe: Option<Arc<dyn RelayProbe>>,
    ) -> Self {
        Self {
            operations,
            preflight,
            relay_probe,
            probe_slot: tokio::sync::Mutex::new(()),
        }
    }
}

#[async_trait]
impl SystemService for DefaultSystemService {
    fn file_log_metrics(&self) -> Vec<FileLogMetrics> {
        self.operations.file_log_metrics()
    }

    async fn probe_relay(&self, target: &str) -> Result<RelayProbeResult, AdminError> {
        let relay = self
            .relay_probe
            .as_ref()
            .ok_or(SystemError::ClusterRequired)?;
        let target = uuid::Uuid::try_parse(target)
            .map_err(|_| SystemError::TargetInvalid)?
            .to_string();
        let source = relay.source_instance_id();
        if target == source {
            return Err(SystemError::TargetIsSelf.into());
        }
        // 诊断与业务共享对端握手名额，同一实例的手动探测不并发、不排队
        let _slot = self
            .probe_slot
            .try_lock()
            .map_err(|_| SystemError::ProbeBusy)?;
        let started = std::time::Instant::now();
        let failure = relay.probe(&target).await.err();
        Ok(RelayProbeResult {
            source_instance_id: source.to_owned(),
            target_instance_id: target,
            elapsed_ms: started.elapsed().as_millis(),
            failure,
        })
    }

    async fn version(&self) -> Result<SystemVersion, AdminError> {
        self.operations.version().await.map_err(map_system_error)
    }

    async fn update_detail(
        &self,
        check: SystemUpdateCheck,
        channel: Option<SystemUpdateChannel>,
    ) -> Result<SystemUpdateDetail, AdminError> {
        self.operations
            .update_detail(check, channel)
            .await
            .map_err(map_system_error)
    }

    fn update_events(&self) -> SystemUpdateEventStream {
        self.operations.update_events()
    }

    async fn perform_update(
        &self,
        target_version: Option<String>,
        channel: Option<SystemUpdateChannel>,
    ) -> Result<SystemOperationAccepted, AdminError> {
        self.operations
            .perform_update(target_version, channel, self.preflight.clone())
            .await
            .map_err(map_system_error)
    }

    async fn update_status(&self) -> Result<SystemUpdateStatus, AdminError> {
        self.operations
            .update_status()
            .await
            .map_err(map_system_error)
    }

    async fn rollback(&self) -> Result<SystemOperationAccepted, AdminError> {
        self.operations
            .rollback(self.preflight.clone())
            .await
            .map_err(map_system_error)
    }

    async fn restart_plan(&self) -> Result<SystemRestartPlan, AdminError> {
        let candidate = self
            .operations
            .restart_candidate()
            .await
            .map_err(map_system_error)?;
        self.preflight
            .plan(candidate)
            .await
            .map_err(map_system_error)
    }

    async fn restart(
        &self,
        confirmation: Option<SystemRestartPlan>,
    ) -> Result<SystemOperationAccepted, AdminError> {
        self.operations
            .restart(Arc::new(ConfirmedPluginRestart {
                preflight: self.preflight.clone(),
                confirmation,
            }))
            .await
            .map_err(map_system_error)
    }
}

fn map_system_error(mut error: SystemOperationError) -> AdminError {
    let failure = if let Some(problem) = error.preflight_problem.take() {
        *problem
    } else {
        match error.kind() {
            SystemOperationErrorKind::Invalid => SystemError::OperationInvalid.into(),
            SystemOperationErrorKind::Conflict => SystemError::OperationConflict.into(),
            SystemOperationErrorKind::Upstream => SystemError::UpstreamFailed.into(),
            SystemOperationErrorKind::Internal => AdminError::internal(error.message()),
        }
    };
    let failure = if error.sensitive_context_redacted() {
        failure.redact_sensitive_context()
    } else {
        failure
    };
    failure.with_source(error)
}
