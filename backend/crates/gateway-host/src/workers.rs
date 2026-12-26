//! Core 任务计划的唯一运行时：注册校验、lease、退避、健康与关闭

use std::collections::{BTreeMap, BTreeSet};
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use futures::FutureExt as _;
use gateway_core::diagnostics::{OperationalDiagnostics, OperationalFailure};
use gateway_core::health::{
    WorkerHealthKey, WorkerHealthSnapshot, WorkerHealthSource, WorkerRuntimeState,
};
use gateway_core::lifecycle::CancellationToken;
use gateway_core::task::{
    DaemonRestartPolicy, DaemonTask, ScheduledTask, WorkerContribution, WorkerCycleContext,
    WorkerDaemonContext, WorkerDefinitionError, WorkerDisabledReason, WorkerId, WorkerKind,
    WorkerLeaderLeaseGuard, WorkerLeaderLeasePort, WorkerLeaseAcquisition, WorkerLeaseRequest,
    WorkerRegistration, WorkerRunnable, WorkerSchedule, WorkerTaskError,
};
use tokio::task::JoinHandle;

/// 进程内所有后台任务的唯一监督器
pub struct WorkerSupervisor {
    cancellation: CancellationToken,
    stop_claiming: CancellationToken,
    claims: tokio::sync::watch::Sender<()>,
    health: Arc<WorkerHealthRegistry>,
    started: AtomicBool,
    handles: Mutex<Vec<(WorkerId, JoinHandle<()>)>>,
}

impl WorkerSupervisor {
    #[must_use]
    pub fn new(cancellation: CancellationToken) -> Self {
        Self {
            stop_claiming: cancellation.child_token(),
            claims: tokio::sync::watch::Sender::new(()),
            cancellation,
            health: Arc::new(WorkerHealthRegistry::default()),
            started: AtomicBool::new(false),
            handles: Mutex::new(Vec::new()),
        }
    }

    #[must_use]
    pub fn health_source(&self) -> Arc<dyn WorkerHealthSource> {
        self.health.clone()
    }

    pub fn scoped_leases(
        &self,
        leases: Arc<dyn WorkerLeaderLeasePort>,
        diagnostics: Arc<dyn OperationalDiagnostics>,
    ) -> ScopedLeases {
        ScopedLeases {
            leases,
            diagnostics,
            health: self.health.clone(),
        }
    }

    /// 校验完整计划并且仅启动一次
    pub fn start(
        &self,
        plan: Vec<WorkerContribution>,
        leader_lease: Arc<dyn WorkerLeaderLeasePort>,
        diagnostics: Arc<dyn OperationalDiagnostics>,
    ) -> Result<(), WorkerStartError> {
        if self
            .started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(WorkerStartError::AlreadyStarted);
        }
        let result = self.start_inner(plan, leader_lease, diagnostics);
        if result.is_err() {
            self.started.store(false, Ordering::Release);
        }
        result
    }

    fn start_inner(
        &self,
        plan: Vec<WorkerContribution>,
        leader_lease: Arc<dyn WorkerLeaderLeasePort>,
        diagnostics: Arc<dyn OperationalDiagnostics>,
    ) -> Result<(), WorkerStartError> {
        tokio::runtime::Handle::try_current().map_err(|_| WorkerStartError::RuntimeUnavailable)?;
        let WorkerPlan {
            registrations,
            disabled,
        } = WorkerPlan::try_from(plan)?;
        self.health.install(&registrations, &disabled);

        let handles = registrations
            .into_values()
            .map(|registration| {
                let id = registration.id.clone();
                // 各进程写入泵覆盖排空窗口，其他任务先停止领取
                let keep_running = id.kind() == WorkerKind::OpsFlush;
                let cancellation = if keep_running {
                    self.cancellation.clone()
                } else {
                    self.stop_claiming.clone()
                };
                let claim = (!keep_running).then(|| self.claims.subscribe());
                let health = Arc::clone(&self.health);
                let diagnostics = Arc::clone(&diagnostics);
                let leader_lease = Arc::clone(&leader_lease);
                let worker = id.clone();
                let handle = tokio::spawn(async move {
                    let _claim = claim;
                    match registration.runnable {
                        WorkerRunnable::Scheduled {
                            schedule,
                            lease,
                            task,
                        } => {
                            supervise_scheduled(
                                worker,
                                task,
                                schedule,
                                lease,
                                leader_lease,
                                cancellation,
                                (health, diagnostics),
                            )
                            .await
                        }
                        WorkerRunnable::Daemon { restart, task } => {
                            supervise_daemon(
                                worker,
                                task,
                                restart,
                                cancellation,
                                (health, diagnostics),
                            )
                            .await
                        }
                    }
                });
                (id, handle)
            })
            .collect();
        *lock_unpoisoned(&self.handles) = handles;
        Ok(())
    }

    pub(crate) async fn drain(&self) {
        self.stop_claiming.cancel();
        self.claims.closed().await;
    }

    /// 先协作取消；所有任务共享同一绝对截止点，逾期任务被 abort，
    /// lease 依赖 TTL 兜底
    /// 每个句柄恰好 join 一次：已在截止点前退出的
    /// 不会被二次 poll，逾期的在 abort 后等待其真正终止
    pub async fn shutdown(&self, timeout: Duration) {
        self.cancellation.cancel();
        let mut shutdown = WorkerShutdown {
            handles: std::mem::take(&mut *lock_unpoisoned(&self.handles)),
            health: &self.health,
        };
        let deadline = tokio::time::Instant::now() + timeout;
        for (worker, handle) in &mut shutdown.handles {
            if tokio::time::timeout_at(deadline, &mut *handle)
                .await
                .is_err()
            {
                tracing::warn!(target: "gateway_shutdown", %worker, "后台任务收尾超时，强制终止");
                handle.abort();
                let _ = handle.await;
            }
        }
    }
}

struct WorkerShutdown<'a> {
    handles: Vec<(WorkerId, JoinHandle<()>)>,
    health: &'a WorkerHealthRegistry,
}

impl Drop for WorkerShutdown<'_> {
    fn drop(&mut self) {
        // shutdown future 可在任一 join 点被丢弃；句柄始终留在同一 owner 内，
        // 防止当前等待或尚未轮到的任务因 JoinHandle 析构而脱离监督
        for (_, handle) in &self.handles {
            handle.abort();
        }
        self.health.stop_all();
    }
}

impl Drop for WorkerSupervisor {
    fn drop(&mut self) {
        self.cancellation.cancel();
        for (_, handle) in lock_unpoisoned(&self.handles).iter() {
            handle.abort();
        }
        self.health.stop_all();
    }
}

struct WorkerPlan {
    registrations: BTreeMap<WorkerId, WorkerRegistration>,
    disabled: BTreeMap<WorkerKind, WorkerDisabledReason>,
}

impl TryFrom<Vec<WorkerContribution>> for WorkerPlan {
    type Error = WorkerStartError;

    fn try_from(plan: Vec<WorkerContribution>) -> Result<Self, Self::Error> {
        let mut registrations = BTreeMap::new();
        let mut disabled = BTreeMap::new();
        for contribution in plan {
            contribution.validate()?;
            match contribution {
                WorkerContribution::Registration(registration) => {
                    let kind = registration.id.kind();
                    if disabled.contains_key(&kind) {
                        return Err(WorkerStartError::KindDisabled(kind));
                    }
                    let id = registration.id.clone();
                    if registrations.insert(id.clone(), registration).is_some() {
                        return Err(WorkerStartError::Duplicate(id));
                    }
                }
                WorkerContribution::Disabled { kind, reason } => {
                    if registrations.keys().any(|id| id.kind() == kind) {
                        return Err(WorkerStartError::KindHasTasks(kind));
                    }
                    if disabled.insert(kind, reason).is_some() {
                        return Err(WorkerStartError::DuplicateDisabled(kind));
                    }
                }
            }
        }
        let active = registrations
            .keys()
            .map(WorkerId::kind)
            .collect::<BTreeSet<_>>();
        let missing = WorkerKind::ALL
            .into_iter()
            .filter(|kind| !active.contains(kind) && !disabled.contains_key(kind))
            .collect::<Vec<_>>();
        if !missing.is_empty() {
            return Err(WorkerStartError::Missing(missing));
        }
        Ok(Self {
            registrations,
            disabled,
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum WorkerStartError {
    #[error("worker supervisor was already started")]
    AlreadyStarted,
    #[error("Tokio runtime is unavailable")]
    RuntimeUnavailable,
    #[error(transparent)]
    InvalidDefinition(#[from] WorkerDefinitionError),
    #[error("worker `{0}` was registered more than once")]
    Duplicate(WorkerId),
    #[error("worker kind `{0}` is disabled")]
    KindDisabled(WorkerKind),
    #[error("worker kind `{0}` already has tasks")]
    KindHasTasks(WorkerKind),
    #[error("worker kind `{0}` was disabled more than once")]
    DuplicateDisabled(WorkerKind),
    #[error("required workers are missing: {0:?}")]
    Missing(Vec<WorkerKind>),
}

#[derive(Clone)]
struct HealthEntry {
    snapshot: WorkerHealthSnapshot,
    success_freshness: Option<Duration>,
}

#[derive(Default)]
struct WorkerHealthRegistry {
    states: Mutex<BTreeMap<WorkerHealthKey, HealthEntry>>,
}

impl WorkerHealthRegistry {
    fn install(
        &self,
        registrations: &BTreeMap<WorkerId, WorkerRegistration>,
        disabled: &BTreeMap<WorkerKind, WorkerDisabledReason>,
    ) {
        let mut states = registrations
            .values()
            .map(|registration| {
                let freshness = match &registration.runnable {
                    WorkerRunnable::Scheduled { schedule, .. } => Some(
                        (*schedule)
                            .interval()
                            .saturating_mul(2)
                            .saturating_add(schedule.maximum_backoff()),
                    ),
                    // daemon 可长期空闲或执行备份，重启退避不约束工作耗时
                    WorkerRunnable::Daemon { .. } => None,
                };
                let key = WorkerHealthKey::Task(registration.id.clone());
                (
                    key.clone(),
                    HealthEntry {
                        snapshot: empty_snapshot(key, WorkerRuntimeState::Starting),
                        success_freshness: freshness,
                    },
                )
            })
            .collect::<BTreeMap<_, _>>();
        states.extend(disabled.keys().map(|kind| {
            let key = WorkerHealthKey::Disabled(*kind);
            (
                key.clone(),
                HealthEntry {
                    snapshot: empty_snapshot(key, WorkerRuntimeState::Disabled),
                    success_freshness: None,
                },
            )
        }));
        *lock_unpoisoned(&self.states) = states;
    }

    fn update(&self, id: &WorkerId, update: impl FnOnce(&mut WorkerHealthSnapshot)) {
        if let Some(entry) =
            lock_unpoisoned(&self.states).get_mut(&WorkerHealthKey::Task(id.clone()))
        {
            update(&mut entry.snapshot);
        }
    }

    fn acquiring(&self, id: &WorkerId) {
        self.update(id, |state| {
            state.state = WorkerRuntimeState::AcquiringLease;
        });
    }

    fn standby(&self, id: &WorkerId) {
        self.update(id, |state| {
            state.state = WorkerRuntimeState::Standby;
            state.consecutive_failures = 0;
            state.last_error = None;
        });
    }

    fn running(
        &self,
        id: &WorkerId,
        fencing_token: Option<gateway_core::task::WorkerFencingToken>,
    ) {
        self.update(id, |state| {
            state.state = WorkerRuntimeState::Running;
            state.last_fencing_token = fencing_token;
        });
    }

    fn succeeded(&self, id: &WorkerId, runtime_state: WorkerRuntimeState, cycles: u64) {
        self.update(id, |state| {
            state.state = runtime_state;
            state.consecutive_failures = 0;
            state.completed_cycles = state.completed_cycles.saturating_add(cycles);
            state.last_success_at = Some(SystemTime::now());
            state.last_error = None;
        });
    }

    fn failed(&self, id: &WorkerId, error: String) -> u32 {
        let mut failures = 0;
        self.update(id, |state| {
            state.state = WorkerRuntimeState::BackingOff;
            state.consecutive_failures = state.consecutive_failures.saturating_add(1);
            state.last_failure_at = Some(SystemTime::now());
            state.last_error = Some(error);
            failures = state.consecutive_failures;
        });
        failures
    }

    fn stopped(&self, id: &WorkerId) {
        self.update(id, |state| state.state = WorkerRuntimeState::Stopped);
    }

    fn stop_all(&self) {
        for entry in lock_unpoisoned(&self.states).values_mut() {
            if entry.snapshot.state != WorkerRuntimeState::Disabled {
                entry.snapshot.state = WorkerRuntimeState::Stopped;
            }
        }
    }
}

impl WorkerHealthSource for WorkerHealthRegistry {
    fn snapshot(&self) -> Vec<WorkerHealthSnapshot> {
        let now = SystemTime::now();
        lock_unpoisoned(&self.states)
            .values()
            .map(|entry| {
                let mut snapshot = entry.snapshot.clone();
                let stale = matches!(
                    snapshot.state,
                    WorkerRuntimeState::Running | WorkerRuntimeState::Idle
                ) && snapshot.last_success_at.is_some_and(|last_success| {
                    now.duration_since(last_success).is_ok_and(|age| {
                        entry
                            .success_freshness
                            .is_some_and(|freshness| age > freshness)
                    })
                });
                if stale {
                    snapshot.state = WorkerRuntimeState::BackingOff;
                    snapshot.last_error = Some("worker success is stale".to_owned());
                }
                snapshot
            })
            .collect()
    }
}

/// 子任务由所属 daemon 跟踪和收尾，实例增减不修改启动时注册的健康检查清单
pub struct ScopedLeases {
    leases: Arc<dyn WorkerLeaderLeasePort>,
    diagnostics: Arc<dyn OperationalDiagnostics>,
    health: Arc<WorkerHealthRegistry>,
}

impl ScopedLeases {
    pub fn spawn(
        &self,
        worker: WorkerId,
        schedule: WorkerSchedule,
        task: Box<dyn ScheduledTask>,
        cancellation: CancellationToken,
    ) -> Result<JoinHandle<()>, WorkerDefinitionError> {
        let lease = WorkerLeaseRequest::try_new(worker.clone(), schedule.leader_lease_ttl())?;
        Ok(tokio::spawn(supervise_scheduled(
            worker,
            task,
            schedule,
            Some(lease),
            self.leases.clone(),
            cancellation,
            (self.health.clone(), self.diagnostics.clone()),
        )))
    }
}

async fn supervise_scheduled(
    id: WorkerId,
    task: Box<dyn ScheduledTask>,
    schedule: WorkerSchedule,
    lease: Option<WorkerLeaseRequest>,
    leader_lease: Arc<dyn WorkerLeaderLeasePort>,
    cancellation: CancellationToken,
    observation: (Arc<WorkerHealthRegistry>, Arc<dyn OperationalDiagnostics>),
) {
    let (health, diagnostics) = observation;
    let mut backoff = schedule.initial_backoff();
    loop {
        if cancellation.is_cancelled() {
            break;
        }
        let outcome = if let Some(request) = lease.clone() {
            health.acquiring(&id);
            acquire_and_run(
                &id,
                task.as_ref(),
                schedule,
                request,
                leader_lease.as_ref(),
                &cancellation,
                &health,
            )
            .await
        } else {
            run_local_cycle(&id, task.as_ref(), &cancellation, &health).await
        };

        let delay = match outcome {
            ScheduledOutcome::Succeeded => {
                health.succeeded(&id, WorkerRuntimeState::Idle, 1);
                backoff = schedule.initial_backoff();
                schedule.interval()
            }
            ScheduledOutcome::Busy(retry_after) => {
                health.standby(&id);
                retry_after
                    .filter(|delay| !delay.is_zero())
                    .unwrap_or(schedule.interval())
                    .min(schedule.maximum_backoff())
            }
            ScheduledOutcome::Failed(error) => {
                record_worker_failure(diagnostics.as_ref(), &id, &error).await;
                let failures = health.failed(&id, error.as_safe_str().to_owned());
                let delay = take_backoff(&mut backoff, schedule.maximum_backoff());
                tracing::warn!(
                    worker = %id,
                    failures,
                    retry_after_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
                    error = %error,
                    "后台任务周期失败"
                );
                delay
            }
            ScheduledOutcome::ShuttingDown => break,
        };
        tokio::select! {
            () = cancellation.cancelled() => break,
            () = tokio::time::sleep(delay) => {}
        }
    }
    health.stopped(&id);
}

async fn acquire_and_run(
    id: &WorkerId,
    task: &dyn ScheduledTask,
    schedule: WorkerSchedule,
    request: WorkerLeaseRequest,
    leader_lease: &dyn WorkerLeaderLeasePort,
    cancellation: &CancellationToken,
    health: &WorkerHealthRegistry,
) -> ScheduledOutcome {
    let acquisition = AssertUnwindSafe(leader_lease.try_acquire(request)).catch_unwind();
    tokio::pin!(acquisition);
    let acquisition = tokio::select! {
        biased;
        () = cancellation.cancelled() => return ScheduledOutcome::ShuttingDown,
        acquisition = &mut acquisition => acquisition,
    };
    match acquisition {
        Ok(Ok(WorkerLeaseAcquisition::Acquired(guard))) => {
            run_leased_cycle(id, task, guard, schedule, cancellation, health).await
        }
        Ok(Ok(WorkerLeaseAcquisition::Busy { retry_after })) => ScheduledOutcome::Busy(retry_after),
        Ok(Err(error)) => {
            ScheduledOutcome::Failed(WorkerTaskError::safe(error.as_safe_str()).with_source(error))
        }
        Err(_) => ScheduledOutcome::Failed(WorkerTaskError::safe("leader lease port panicked")),
    }
}

async fn run_local_cycle(
    id: &WorkerId,
    task: &dyn ScheduledTask,
    cancellation: &CancellationToken,
    health: &WorkerHealthRegistry,
) -> ScheduledOutcome {
    health.running(id, None);
    let cycle_cancel = CancellationToken::new();
    let cycle = AssertUnwindSafe(task.run_cycle(WorkerCycleContext::new(
        id.clone(),
        None,
        cycle_cancel.clone(),
    )))
    .catch_unwind();
    tokio::pin!(cycle);
    tokio::select! {
        biased;
        () = cancellation.cancelled() => {
            cycle_cancel.cancel();
            let _ = cycle.await;
            ScheduledOutcome::ShuttingDown
        }
        outcome = &mut cycle => task_result(outcome),
    }
}

async fn run_leased_cycle(
    id: &WorkerId,
    task: &dyn ScheduledTask,
    mut guard: Box<dyn WorkerLeaderLeaseGuard>,
    schedule: WorkerSchedule,
    cancellation: &CancellationToken,
    health: &WorkerHealthRegistry,
) -> ScheduledOutcome {
    let fencing_token = match std::panic::catch_unwind(AssertUnwindSafe(|| guard.fencing_token())) {
        Ok(token) => token,
        Err(_) => {
            return ScheduledOutcome::Failed(WorkerTaskError::safe("leader lease guard panicked"));
        }
    };
    health.running(id, Some(fencing_token));
    let cycle_cancel = CancellationToken::new();
    let cycle = AssertUnwindSafe(task.run_cycle(WorkerCycleContext::new(
        id.clone(),
        Some(fencing_token),
        cycle_cancel.clone(),
    )))
    .catch_unwind();
    tokio::pin!(cycle);
    // 通知业务停止后仍续租到本轮收尾，避免新节点与旧节点同时持有任务
    // 独立 poll 两个 future，续租被阻塞时也能及时通知业务取消
    let outcome = {
        let renewals = async {
            let interval = schedule.leader_lease_renewal_interval();
            loop {
                tokio::time::sleep(interval).await;
                if let Err(error) = renew_guard(guard.as_mut(), interval).await {
                    break error;
                }
            }
        };
        tokio::pin!(renewals);
        loop {
            tokio::select! {
                biased;
                () = cancellation.cancelled(), if !cycle_cancel.is_cancelled() => {
                    cycle_cancel.cancel();
                }
                result = &mut cycle => break if cancellation.is_cancelled() {
                    ScheduledOutcome::ShuttingDown
                } else {
                    task_result(result)
                },
                error = &mut renewals => {
                    cycle_cancel.cancel();
                    let _ = cycle.await;
                    break ScheduledOutcome::Failed(error);
                }
            }
        }
    };
    match release_guard(guard, schedule.leader_lease_renewal_interval()).await {
        Ok(()) => outcome,
        Err(cleanup) => match outcome {
            ScheduledOutcome::Failed(error) => {
                ScheduledOutcome::Failed(error.with_cleanup(cleanup))
            }
            _ => ScheduledOutcome::Failed(cleanup),
        },
    }
}

async fn renew_guard(
    guard: &mut dyn WorkerLeaderLeaseGuard,
    timeout: Duration,
) -> Result<(), WorkerTaskError> {
    let future = AssertUnwindSafe(guard.renew()).catch_unwind();
    match tokio::time::timeout(timeout, future).await {
        Ok(Ok(Ok(()))) => Ok(()),
        Ok(Ok(Err(error))) => Err(WorkerTaskError::safe(error.as_safe_str()).with_source(error)),
        Ok(Err(_)) => Err(WorkerTaskError::safe("leader lease renewal panicked")),
        Err(_) => Err(WorkerTaskError::safe("leader lease renewal timed out")),
    }
}

async fn release_guard(
    guard: Box<dyn WorkerLeaderLeaseGuard>,
    timeout: Duration,
) -> Result<(), WorkerTaskError> {
    let future = std::panic::catch_unwind(AssertUnwindSafe(|| guard.release()))
        .map_err(|_| WorkerTaskError::safe("leader lease release panicked"))?;
    match tokio::time::timeout(timeout, AssertUnwindSafe(future).catch_unwind()).await {
        Ok(Ok(Ok(()))) => Ok(()),
        Ok(Ok(Err(error))) => Err(WorkerTaskError::safe(error.as_safe_str()).with_source(error)),
        Ok(Err(_)) => Err(WorkerTaskError::safe("leader lease release panicked")),
        Err(_) => Err(WorkerTaskError::safe("leader lease release timed out")),
    }
}

async fn supervise_daemon(
    id: WorkerId,
    task: Box<dyn DaemonTask>,
    restart: DaemonRestartPolicy,
    cancellation: CancellationToken,
    observation: (Arc<WorkerHealthRegistry>, Arc<dyn OperationalDiagnostics>),
) {
    let (health, diagnostics) = observation;
    let mut backoff = restart.initial_backoff();
    loop {
        // 写入任务在首次调度前或重启退避期间仍可能接收数据，关闭时只驱动其排空分支
        if cancellation.is_cancelled() && id.kind() != WorkerKind::OpsFlush {
            break;
        }
        health.running(&id, None);
        let context = WorkerDaemonContext::new(CancellationToken::new());
        let run = AssertUnwindSafe(async { task.run(context.clone()).await }).catch_unwind();
        tokio::pin!(run);
        let mut completed = 0;
        let result = loop {
            let outcome = tokio::select! {
                biased;
                () = cancellation.cancelled() => {
                    context.cancellation().cancel();
                    let _ = run.await;
                    break None;
                }
                result = &mut run => Some(result),
                () = context.progress_since(completed) => None,
            };
            // 成功与退出可在同一 poll 内发生，先消费进度再记录本次退出故障
            let cycles = context.completed_cycles();
            if cycles > completed {
                health.succeeded(&id, WorkerRuntimeState::Running, cycles - completed);
                completed = cycles;
                backoff = restart.initial_backoff();
            }
            if let Some(result) = outcome {
                break Some(result);
            }
        };
        context.cancellation().cancel();
        let Some(result) = result else { break };
        let error = match result {
            Ok(Ok(())) => WorkerTaskError::safe("daemon exited unexpectedly"),
            Ok(Err(error)) => error,
            Err(_) => WorkerTaskError::safe("daemon panicked"),
        };
        let delay = take_backoff(&mut backoff, restart.maximum_backoff());
        record_worker_failure(diagnostics.as_ref(), &id, &error).await;
        let failures = health.failed(&id, error.as_safe_str().to_owned());
        tracing::warn!(
            worker = %id,
            failures,
            retry_after_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
            error = %error,
            "长驻任务将重启"
        );
        tokio::select! {
            () = cancellation.cancelled() => {},
            () = tokio::time::sleep(delay) => {}
        }
    }
    health.stopped(&id);
}

enum ScheduledOutcome {
    Succeeded,
    Busy(Option<Duration>),
    Failed(WorkerTaskError),
    ShuttingDown,
}

fn task_result(
    result: Result<Result<(), WorkerTaskError>, Box<dyn std::any::Any + Send>>,
) -> ScheduledOutcome {
    match result {
        Ok(Ok(())) => ScheduledOutcome::Succeeded,
        Ok(Err(error)) => ScheduledOutcome::Failed(error),
        Err(_) => ScheduledOutcome::Failed(WorkerTaskError::safe("worker panicked")),
    }
}

fn empty_snapshot(key: WorkerHealthKey, state: WorkerRuntimeState) -> WorkerHealthSnapshot {
    WorkerHealthSnapshot {
        key,
        state,
        consecutive_failures: 0,
        completed_cycles: 0,
        last_fencing_token: None,
        last_success_at: None,
        last_failure_at: None,
        last_error: None,
    }
}

fn take_backoff(backoff: &mut Duration, maximum: Duration) -> Duration {
    let delay = *backoff;
    *backoff = backoff.checked_mul(2).unwrap_or(maximum).min(maximum);
    delay
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

async fn record_worker_failure(
    diagnostics: &dyn OperationalDiagnostics,
    id: &WorkerId,
    error: &WorkerTaskError,
) {
    let mut failure =
        OperationalFailure::new("worker", "run", "worker_failed", error.as_safe_str());
    failure.correlation_id = Some(id.to_string());
    failure.details = error.error_details();
    if diagnostics.record_failure(failure).await.is_err() {
        tracing::warn!(worker = %id, "worker diagnostic could not be recorded");
    }
}
