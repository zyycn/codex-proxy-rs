//! 验证启动时准入恢复的精确事实、调用顺序与失败拒绝

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use futures::future::BoxFuture;
use gateway_core::concurrency::{
    ConcurrencyWaitQueue, QueueRejection, SharedPosition, SharedWaitQueue, WaitPriority,
};
use gateway_core::engine::admission::{
    ClientAdmissionDecision, ClientAdmissionError, ClientAdmissionPort, ClientAdmissionRecovery,
    ClientAdmissionRecoveryPort, ClientAdmissionRequest, ClientAdmissionRestoreResult,
    RecentAdmissionFact, RunningAdmissionFact, restore_client_admission_startup,
};
use gateway_core::engine::{
    AttemptRecord, ExecutionStore, IntermediateFailure, ModelRequestFinalization, ModelRequestId,
    NewModelRequest, RecoveryReport,
};
use gateway_core::error::{StoreError, StoreErrorKind};
use gateway_core::policy::ClientApiKeyId;
use gateway_core::upstream::UpstreamSendState;

#[test]
fn client_admission_startup_recovery_should_preserve_order_and_exact_facts() {
    futures::executor::block_on(async {
        let now = SystemTime::now();
        let request = ModelRequestId::new("req_recovery").expect("request id");
        let recovery = ClientAdmissionRecovery {
            client_api_key_id: ClientApiKeyId::new("key_recovery").expect("key id"),
            recent_requests: vec![RecentAdmissionFact {
                model_request_id: request.clone(),
                started_at: now - Duration::from_secs(2),
            }],
            running_requests: vec![RunningAdmissionFact {
                model_request_id: request,
                expires_at: now + Duration::from_secs(30),
            }],
        };
        let recoveries = ScriptedRecoveries::new(Ok(vec![recovery.clone()]));
        let admissions = RecordingAdmissions::default();
        let report = restore_client_admission_startup(
            &RecoveryStore::success(2),
            &recoveries,
            &admissions,
            now,
        )
        .await
        .expect("startup recovery");

        assert_eq!(report.expired_model_requests, 2);
        assert_eq!(report.restored_clients, 1);
        assert_eq!(
            admissions.restored.lock().expect("restored").as_slice(),
            &[recovery]
        );
    });
}

#[test]
fn client_admission_startup_recovery_should_fail_closed_at_each_boundary() {
    futures::executor::block_on(async {
        let now = SystemTime::now();
        assert!(
            restore_client_admission_startup(
                &RecoveryStore::failure(),
                &ScriptedRecoveries::new(Ok(Vec::new())),
                &RecordingAdmissions::default(),
                now,
            )
            .await
            .is_err()
        );
        assert!(
            restore_client_admission_startup(
                &RecoveryStore::success(0),
                &ScriptedRecoveries::new(Err(ClientAdmissionError(None))),
                &RecordingAdmissions::default(),
                now,
            )
            .await
            .is_err()
        );
        let admissions = RecordingAdmissions {
            fail_restore: true,
            ..RecordingAdmissions::default()
        };
        assert!(
            restore_client_admission_startup(
                &RecoveryStore::success(0),
                &ScriptedRecoveries::new(Ok(vec![empty_recovery()])),
                &admissions,
                now,
            )
            .await
            .is_err()
        );
    });
}

fn empty_recovery() -> ClientAdmissionRecovery {
    ClientAdmissionRecovery {
        client_api_key_id: ClientApiKeyId::new("key_empty").expect("key id"),
        recent_requests: Vec::new(),
        running_requests: Vec::new(),
    }
}

struct RecoveryStore(Result<RecoveryReport, StoreError>);

impl RecoveryStore {
    fn success(requests: u64) -> Self {
        Self(Ok(RecoveryReport { requests }))
    }

    fn failure() -> Self {
        Self(Err(StoreError::new(StoreErrorKind::Unavailable)))
    }
}

#[async_trait]
impl ExecutionStore for RecoveryStore {
    async fn create_model_request(&self, _: NewModelRequest) -> Result<(), StoreError> {
        unreachable!()
    }
    async fn record_attempt(&self, _: AttemptRecord) -> Result<(), StoreError> {
        unreachable!()
    }
    async fn mark_send_state(
        &self,
        _: &ModelRequestId,
        _: UpstreamSendState,
    ) -> Result<(), StoreError> {
        unreachable!()
    }
    async fn mark_downstream_committed(
        &self,
        _: &ModelRequestId,
        _: SystemTime,
        _: Option<u16>,
    ) -> Result<(), StoreError> {
        unreachable!()
    }
    async fn record_client_status(&self, _: &ModelRequestId, _: u16) -> Result<(), StoreError> {
        unreachable!()
    }
    async fn record_intermediate_failure(&self, _: IntermediateFailure) -> Result<(), StoreError> {
        unreachable!()
    }
    async fn finalize_model_request(&self, _: ModelRequestFinalization) -> Result<(), StoreError> {
        unreachable!()
    }
    async fn recover_expired(&self, _: SystemTime) -> Result<RecoveryReport, StoreError> {
        self.0.clone()
    }
}

struct ScriptedRecoveries(
    Mutex<VecDeque<Result<Vec<ClientAdmissionRecovery>, ClientAdmissionError>>>,
);

impl ScriptedRecoveries {
    fn new(result: Result<Vec<ClientAdmissionRecovery>, ClientAdmissionError>) -> Self {
        Self(Mutex::new(VecDeque::from([result])))
    }
}

impl ClientAdmissionRecoveryPort for ScriptedRecoveries {
    fn load_recovery(
        &self,
        _: SystemTime,
    ) -> BoxFuture<'_, Result<Vec<ClientAdmissionRecovery>, ClientAdmissionError>> {
        Box::pin(async move {
            self.0
                .lock()
                .expect("recovery script")
                .pop_front()
                .expect("script")
        })
    }
}

#[derive(Default)]
struct RecordingAdmissions {
    waiting: ConcurrencyWaitQueue<ClientApiKeyId>,
    restored: Mutex<Vec<ClientAdmissionRecovery>>,
    fail_restore: bool,
}

impl ClientAdmissionPort for RecordingAdmissions {
    fn admission_wait_queue(&self) -> ConcurrencyWaitQueue<ClientApiKeyId> {
        self.waiting.clone()
    }

    fn abandon(
        &self,
        key: &gateway_core::policy::ClientApiKeyId,
        request: &gateway_core::engine::ModelRequestId,
    ) {
        let _ = futures::FutureExt::now_or_never(self.release(key, request));
    }

    fn admit(
        &self,
        _: ClientAdmissionRequest,
    ) -> BoxFuture<'_, Result<ClientAdmissionDecision, ClientAdmissionError>> {
        unreachable!()
    }
    fn release<'a>(
        &'a self,
        _: &'a ClientApiKeyId,
        _: &'a ModelRequestId,
    ) -> BoxFuture<'a, Result<bool, ClientAdmissionError>> {
        unreachable!()
    }
    fn restore(
        &self,
        recovery: ClientAdmissionRecovery,
    ) -> BoxFuture<'_, Result<ClientAdmissionRestoreResult, ClientAdmissionError>> {
        Box::pin(async move {
            if self.fail_restore {
                return Err(ClientAdmissionError(None));
            }
            self.restored.lock().expect("restored").push(recovery);
            Ok(ClientAdmissionRestoreResult {
                restored_recent_requests: 1,
                restored_running_requests: 1,
            })
        })
    }
}

struct UnavailableQueue;

impl SharedWaitQueue<ClientApiKeyId> for UnavailableQueue {
    fn depths<'a>(
        &'a self,
        _: &'a [ClientApiKeyId],
    ) -> BoxFuture<'a, Result<Vec<usize>, QueueRejection>> {
        Box::pin(async { Err(QueueRejection::Unavailable) })
    }

    fn enqueue<'a>(
        &'a self,
        _: &'a ClientApiKeyId,
        _: WaitPriority,
        _: Option<std::num::NonZeroU64>,
        _: u32,
        _: usize,
        _: Duration,
    ) -> BoxFuture<'a, Result<SharedPosition<ClientApiKeyId>, QueueRejection>> {
        Box::pin(async { Err(QueueRejection::Unavailable) })
    }
}

#[test]
fn cluster_admission_never_replays_peer_occupancy_or_falls_back_to_local_waiting() {
    use gateway_core::concurrency::{CapacityWait, ConcurrencyQueuePolicy, ConcurrencyWaitBudget};

    futures::executor::block_on(async {
        let admissions = RecordingAdmissions {
            waiting: ConcurrencyWaitQueue::shared(Arc::new(UnavailableQueue)),
            ..RecordingAdmissions::default()
        };
        let recoveries = ScriptedRecoveries::new(Ok(vec![empty_recovery()]));
        let report = restore_client_admission_startup(
            &RecoveryStore::failure(),
            &recoveries,
            &admissions,
            SystemTime::now(),
        )
        .await
        .unwrap();
        assert_eq!(report.restored_clients, 0);
        assert_eq!(recoveries.0.lock().unwrap().len(), 1);
        assert!(admissions.restored.lock().unwrap().is_empty());
        let budget = ConcurrencyWaitBudget::default();
        let policy = ConcurrencyQueuePolicy {
            max_waiting: 1,
            timeout: Duration::from_secs(1),
        };
        let mut waiter = CapacityWait::new(&admissions.waiting, policy, None, &budget);
        let key = ClientApiKeyId::new("shared").unwrap();
        assert_eq!(
            waiter.wait(std::slice::from_ref(&key)).await,
            Err(QueueRejection::Unavailable)
        );
        assert!(!admissions.waiting.has_waiters(&key));
    });
}
