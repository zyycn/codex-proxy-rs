//! 在进程内应答准入、续接、账本和观测端口，成功请求必须完成终态写入与结算。

use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::SystemTime,
};

use async_trait::async_trait;
use futures::future::BoxFuture;
use gateway_core::{
    diagnostics::{OperationalDiagnostics, OperationalFailure},
    engine::{
        AttemptRecord, ExecutionOutcome, ExecutionStore, IntermediateFailure,
        ModelRequestFinalization, ModelRequestId, NewModelRequest, RecoveryReport,
        admission::{
            ClientAdmissionDecision, ClientAdmissionError, ClientAdmissionPort,
            ClientAdmissionRecovery, ClientAdmissionRequest, ClientAdmissionRestoreResult,
        },
        budget::{ClientBudgetCharge, ClientBudgetError, ClientBudgetPort},
        continuation::{
            NativeContinuationPin, NativeContinuationPort, NativeContinuationStoreError,
            PreviousResponseId,
        },
        execution::ClientApiKeyUsageSink,
    },
    error::{GatewayError, StoreError},
    policy::ClientApiKeyId,
    routing::ConfigRevision,
    upstream::UpstreamSendState,
};

#[derive(Default)]
pub struct Memory {
    finalized: AtomicU64,
    settled: AtomicU64,
}

impl Memory {
    pub fn verify(&self) {
        let finalized = self.finalized.load(Ordering::Relaxed);
        assert!(finalized > 0);
        assert_eq!(self.settled.load(Ordering::Relaxed), finalized);
    }
}

impl ClientApiKeyUsageSink for Memory {
    fn record_used(&self, _: &ClientApiKeyId) {}
}

#[async_trait]
impl OperationalDiagnostics for Memory {
    async fn record_failure(&self, _: OperationalFailure) -> Result<(), StoreError> {
        panic!("成功请求不应写入故障诊断")
    }
}

#[async_trait]
impl ExecutionStore for Memory {
    async fn create_model_request(&self, _: NewModelRequest) -> Result<(), StoreError> {
        Ok(())
    }
    async fn record_attempt(&self, _: AttemptRecord) -> Result<(), StoreError> {
        Ok(())
    }

    async fn mark_send_state(
        &self,
        _: &ModelRequestId,
        _: UpstreamSendState,
    ) -> Result<(), StoreError> {
        Ok(())
    }

    async fn mark_downstream_committed(
        &self,
        _: &ModelRequestId,
        _: SystemTime,
        _: Option<u16>,
    ) -> Result<(), StoreError> {
        Ok(())
    }

    async fn record_client_status(&self, _: &ModelRequestId, _: u16) -> Result<(), StoreError> {
        Ok(())
    }

    async fn record_intermediate_failure(&self, _: IntermediateFailure) -> Result<(), StoreError> {
        panic!("成功请求不应重试")
    }

    async fn finalize_model_request(
        &self,
        result: ModelRequestFinalization,
    ) -> Result<(), StoreError> {
        assert_eq!(result.outcome, ExecutionOutcome::Succeeded);
        assert_eq!(result.attempt_count, 1);
        assert_eq!(result.client_status_code, Some(200));
        assert!(result.cost.total().is_some());
        self.finalized.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    async fn recover_expired(&self, _: SystemTime) -> Result<RecoveryReport, StoreError> {
        Ok(RecoveryReport::default())
    }
}

impl ClientBudgetPort for Memory {
    fn admit(
        &self,
        _: ClientApiKeyId,
        _: ConfigRevision,
    ) -> BoxFuture<'_, Result<Option<ConfigRevision>, GatewayError>> {
        Box::pin(async { Ok(None) })
    }

    fn settle(&self, charge: ClientBudgetCharge) -> BoxFuture<'_, Result<(), ClientBudgetError>> {
        Box::pin(async move {
            assert!(charge.amount_usd.scaled() > 0);
            self.settled.fetch_add(1, Ordering::Relaxed);
            Ok(())
        })
    }
}

impl NativeContinuationPort for Memory {
    fn resolve<'a>(
        &'a self,
        _: &'a ClientApiKeyId,
        _: &'a PreviousResponseId,
    ) -> BoxFuture<'a, Result<Option<NativeContinuationPin>, NativeContinuationStoreError>> {
        Box::pin(async { Ok(None) })
    }

    fn record(
        &self,
        _: NativeContinuationPin,
    ) -> BoxFuture<'_, Result<(), NativeContinuationStoreError>> {
        Box::pin(async { Ok(()) })
    }
}

impl ClientAdmissionPort for Memory {
    fn abandon(&self, _: &ClientApiKeyId, _: &ModelRequestId) {}

    fn admit(
        &self,
        _: ClientAdmissionRequest,
    ) -> BoxFuture<'_, Result<ClientAdmissionDecision, ClientAdmissionError>> {
        Box::pin(async { Ok(ClientAdmissionDecision::Granted) })
    }

    fn release<'a>(
        &'a self,
        _: &'a ClientApiKeyId,
        _: &'a ModelRequestId,
    ) -> BoxFuture<'a, Result<bool, ClientAdmissionError>> {
        Box::pin(async { Ok(true) })
    }

    fn restore(
        &self,
        _: ClientAdmissionRecovery,
    ) -> BoxFuture<'_, Result<ClientAdmissionRestoreResult, ClientAdmissionError>> {
        Box::pin(async { Ok(ClientAdmissionRestoreResult::default()) })
    }
}
