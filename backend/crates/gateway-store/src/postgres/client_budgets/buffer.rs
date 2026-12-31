//! 费用登记与后台落库分离，准入同时检查尚未落库的精确费用

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    num::NonZeroUsize,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use futures::future::BoxFuture;
use gateway_core::{
    diagnostics::{OperationalDiagnostics, OperationalFailure},
    engine::{
        ModelRequestId,
        budget::{
            ClientBudgetCharge, ClientBudgetError, ClientBudgetPort, ClientBudgetRegistration,
        },
    },
    error::{ErrorDetails, GatewayError},
    policy::ClientApiKeyId,
    routing::ConfigRevision,
    task::{DaemonTask, WorkerDaemonContext, WorkerTaskError},
};
use tokio::sync::Notify;

use super::{
    ADMISSION_TIMEOUT, PgClientBudgetStore, WRITE_BATCH_SIZE, journal::Completion,
    store::unavailable,
};

const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const DRAIN_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Default)]
struct PendingCharges {
    by_key: BTreeMap<String, BTreeMap<String, ClientBudgetCharge>>,
    ready: VecDeque<(String, String)>,
    count: usize,
    closing: bool,
}

#[derive(Default)]
struct BudgetQueue {
    pending: Mutex<PendingCharges>,
    changed: Notify,
}

/// 单机批量写入，集群同步提交，失败后都由受监督的 writer 沿用原请求 ID 重试
pub struct BufferedClientBudgetStore {
    inner: Arc<PgClientBudgetStore>,
    queue: Arc<BudgetQueue>,
    capacity: NonZeroUsize,
}

impl BufferedClientBudgetStore {
    #[must_use]
    pub fn new(
        inner: PgClientBudgetStore,
        diagnostics: Arc<dyn OperationalDiagnostics>,
    ) -> (Self, ClientBudgetWriter) {
        Self::with_capacity(inner, super::DEFAULT_PENDING_CAPACITY, diagnostics)
    }

    #[must_use]
    pub fn with_capacity(
        inner: PgClientBudgetStore,
        capacity: NonZeroUsize,
        diagnostics: Arc<dyn OperationalDiagnostics>,
    ) -> (Self, ClientBudgetWriter) {
        let inner = Arc::new(inner);
        let queue = Arc::new(BudgetQueue::default());
        (
            Self {
                inner: inner.clone(),
                queue: queue.clone(),
                capacity,
            },
            ClientBudgetWriter {
                inner,
                queue,
                diagnostics,
                batch_limits: tokio::sync::Mutex::new(BTreeMap::new()),
            },
        )
    }

    fn pending_for(
        &self,
        key_id: &ClientApiKeyId,
    ) -> Result<Vec<ClientBudgetCharge>, GatewayError> {
        let state = self.queue.pending.lock().map_err(|_| unavailable())?;
        if state.closing || state.count >= self.capacity.get() {
            return Err(unavailable());
        }
        Ok(state
            .by_key
            .get(key_id.as_str())
            .map(|charges| charges.values().cloned().collect())
            .unwrap_or_default())
    }
}

impl ClientBudgetPort for BufferedClientBudgetStore {
    fn register(
        &self,
        key_id: ClientApiKeyId,
        request_id: ModelRequestId,
        revision: ConfigRevision,
    ) -> BoxFuture<'_, Result<ClientBudgetRegistration, GatewayError>> {
        Box::pin(async move {
            let pending = self.pending_for(&key_id)?;
            self.inner
                .register_with_pending(
                    key_id,
                    &pending,
                    request_id,
                    revision,
                    Some(ADMISSION_TIMEOUT),
                )
                .await
        })
    }

    fn admit(
        &self,
        key_id: ClientApiKeyId,
        revision: ConfigRevision,
    ) -> BoxFuture<'_, Result<Option<ConfigRevision>, GatewayError>> {
        Box::pin(async move {
            let pending = self.pending_for(&key_id)?;
            self.inner
                .admit_with_pending(key_id, &pending, revision, Some(ADMISSION_TIMEOUT))
                .await
        })
    }

    fn settle(&self, charge: ClientBudgetCharge) -> BoxFuture<'_, Result<(), ClientBudgetError>> {
        Box::pin(async move {
            let result = if let Some(registry) = &self.inner.journal {
                match tokio::time::timeout(WRITE_TIMEOUT, async {
                    let completion = registry
                        .record_completion(&self.inner.pool, &charge)
                        .await?;
                    match completion {
                        Completion::Posted => Ok(()),
                        Completion::Pending => registry.batches.commit(&self.inner, &charge).await,
                    }
                })
                .await
                {
                    Ok(Ok(())) => return Ok(()),
                    Ok(Err(error)) => Err(error),
                    Err(source) => Err(ClientBudgetError(Some(source.into()))),
                }
            } else {
                Ok(())
            };
            let mut state = self
                .queue
                .pending
                .lock()
                .map_err(|_| ClientBudgetError(None))?;
            let key = charge.key_id.as_str().to_owned();
            let request = charge.request_id.as_str().to_owned();
            let charges = state.by_key.entry(key.clone()).or_default();
            if charges.contains_key(&request) {
                return result;
            }
            charges.insert(request.clone(), charge);
            state.ready.push_back((key, request));
            state.count += 1;
            // 达到容量后拒绝新准入，但已准入请求的费用必须接收，不能丢弃或反向等待写入
            self.queue.changed.notify_one();
            if state.closing {
                return Err(ClientBudgetError(None));
            }
            result
        })
    }
}

/// 每次仅占一个写入任务；任务重启、取消和超时后仍保留同一笔费用
pub struct ClientBudgetWriter {
    inner: Arc<PgClientBudgetStore>,
    queue: Arc<BudgetQueue>,
    diagnostics: Arc<dyn OperationalDiagnostics>,
    // 独占 writer，同时保留各 Key 跨任务重启的缩批进度
    batch_limits: tokio::sync::Mutex<BTreeMap<String, usize>>,
}

struct PendingWrite {
    queue: Arc<BudgetQueue>,
    key: String,
    charges: Vec<ClientBudgetCharge>,
}

impl PendingWrite {
    fn complete(&mut self) -> Result<bool, WorkerTaskError> {
        let mut state = self.queue.pending.lock().map_err(|_| queue_error())?;
        let charges = state.by_key.get_mut(&self.key).ok_or_else(queue_error)?;
        let before = charges.len();
        // 在同一临界区解除重排队责任，避免 Drop 再次加锁并碰到同 ID 的新登记
        for charge in self.charges.drain(..) {
            charges.remove(charge.request_id.as_str());
        }
        let removed = before - charges.len();
        let empty = charges.is_empty();
        state.count -= removed;
        if empty {
            state.by_key.remove(&self.key);
        }
        Ok(empty)
    }
}

impl Drop for PendingWrite {
    fn drop(&mut self) {
        if self.charges.is_empty() {
            return;
        }
        let Ok(mut state) = self.queue.pending.lock() else {
            return;
        };
        // 只有提交确认后才移除；future 被取消时重排队，由请求 ID 处理提交结果未知
        for charge in &self.charges {
            let request = charge.request_id.as_str();
            if state
                .by_key
                .get(&self.key)
                .is_some_and(|charges| charges.contains_key(request))
            {
                state
                    .ready
                    .push_back((self.key.clone(), request.to_owned()));
                self.queue.changed.notify_one();
            }
        }
    }
}

impl ClientBudgetWriter {
    /// 集群登记续期与过期恢复独立受监督，单机没有登记表写入任务
    pub fn recovery_worker(&self) -> Option<impl DaemonTask + use<>> {
        self.charge_maintenance(true)
    }

    pub(crate) fn renewal_worker(&self) -> Option<impl DaemonTask + use<>> {
        self.charge_maintenance(false)
    }

    fn charge_maintenance(
        &self,
        recover_expired: bool,
    ) -> Option<super::journal::ChargeMaintenance> {
        self.inner.journal.as_ref()?;
        Some(super::journal::ChargeMaintenance {
            store: self.inner.clone(),
            recover_expired,
        })
    }

    fn next(
        &self,
        batch_limits: &BTreeMap<String, usize>,
        eligible: impl Fn(&str) -> bool,
    ) -> Result<Option<PendingWrite>, WorkerTaskError> {
        let mut state = self.queue.pending.lock().map_err(|_| queue_error())?;
        let Some(index) = state.ready.iter().position(|(key, _)| eligible(key)) else {
            return Ok(None);
        };
        let (key, first) = state.ready.remove(index).ok_or_else(queue_error)?;
        let PendingCharges { by_key, ready, .. } = &mut *state;
        let pending = by_key.get(&key).ok_or_else(queue_error)?;
        let limit = batch_limits
            .get(&key)
            .copied()
            .unwrap_or(WRITE_BATCH_SIZE)
            .min(pending.len());
        let mut charges = Vec::with_capacity(limit);
        charges.push(pending.get(&first).ok_or_else(queue_error)?.clone());
        // 单笔费用直接出队，多笔才查找同 Key 的其余请求，保持其他 Key 的相对顺序
        if limit > 1 {
            ready.retain(|(candidate, request)| {
                if candidate == &key
                    && charges.len() < limit
                    && let Some(charge) = pending.get(request)
                {
                    charges.push(charge.clone());
                    return false;
                }
                true
            });
        }
        Ok(Some(PendingWrite {
            queue: self.queue.clone(),
            key,
            charges,
        }))
    }

    async fn write(
        &self,
        batch_limits: &mut BTreeMap<String, usize>,
        pending: &mut PendingWrite,
    ) -> Result<(), WorkerTaskError> {
        let started = Instant::now();
        let result =
            match tokio::time::timeout(WRITE_TIMEOUT, self.inner.settle_charges(&pending.charges))
                .await
            {
                Ok(result) => result,
                Err(source) => Err(ClientBudgetError(Some(source.into()))),
            };
        if let Err(source) = result {
            // 失败后只缩小当前 Key，避免固定大批次持续超过写入时限
            batch_limits.insert(pending.key.clone(), (pending.charges.len() / 2).max(1));
            let mut failure = OperationalFailure::new(
                "store",
                "settle_client_budget",
                "budget_unavailable",
                "Client budget settlement failed; background writer will retry",
            );
            failure.correlation_id = pending
                .charges
                .first()
                .map(|charge| charge.request_id.as_str().to_owned());
            failure.details = ErrorDetails::capture(Some(&source.clone().into()), None, false);
            let _ = self.diagnostics.record_failure(failure).await;
            return Err(
                WorkerTaskError::safe("client budget settlement failed").with_source(source)
            );
        }
        let written = pending.charges.len();
        if pending.complete()? {
            batch_limits.remove(&pending.key);
        } else if let Some(limit) = batch_limits.get_mut(&pending.key)
            && written == *limit
            && started.elapsed() < WRITE_TIMEOUT / 4
        {
            // 满批写入足够快才恢复吞吐，保留余量避免慢库反复放大到超时
            *limit = (*limit * 2).min(WRITE_BATCH_SIZE);
            if *limit == WRITE_BATCH_SIZE {
                batch_limits.remove(&pending.key);
            }
        }
        Ok(())
    }

    async fn drain(
        &self,
        batch_limits: &mut BTreeMap<String, usize>,
    ) -> Result<(), WorkerTaskError> {
        self.queue
            .pending
            .lock()
            .map_err(|_| queue_error())?
            .closing = true;
        let result = tokio::time::timeout(DRAIN_TIMEOUT, async {
            // 失败批次由 Drop 重新入队，同一轮排空跳过该 Key，给其他 Key 留出落库机会
            let mut failed_keys = BTreeSet::new();
            let mut first_error = None;
            while let Some(mut pending) =
                self.next(batch_limits, |key| !failed_keys.contains(key))?
            {
                if let Err(error) = self.write(batch_limits, &mut pending).await {
                    failed_keys.insert(pending.key.clone());
                    first_error.get_or_insert(error);
                }
            }
            first_error.map_or(Ok(()), Err)
        })
        .await;
        let result = result
            .map_err(|source| {
                WorkerTaskError::safe("client budget shutdown drain timed out").with_source(source)
            })
            .and_then(std::convert::identity);
        if let Err(error) = &result {
            tracing::warn!(operation = "settle_client_budget", %error, "费用队列关闭排空未完成");
        }
        result
    }
}

impl DaemonTask for ClientBudgetWriter {
    fn run(&self, context: WorkerDaemonContext) -> BoxFuture<'_, Result<(), WorkerTaskError>> {
        Box::pin(async move {
            let mut batch_limits = self.batch_limits.lock().await;
            loop {
                let write = async {
                    match self.next(&batch_limits, |_| true)? {
                        Some(mut pending) => {
                            self.write(&mut batch_limits, &mut pending).await?;
                            context.succeeded();
                        }
                        None => self.queue.changed.notified().await,
                    }
                    Ok::<(), WorkerTaskError>(())
                };
                tokio::select! {
                    biased;
                    () = context.cancellation().cancelled() => return self.drain(&mut batch_limits).await,
                    result = write => result?,
                }
            }
        })
    }
}

impl Drop for ClientBudgetWriter {
    fn drop(&mut self) {
        if let Ok(mut state) = self.queue.pending.lock() {
            state.closing = true;
            if state.count > 0 {
                tracing::warn!(
                    operation = "settle_client_budget",
                    pending_charges = state.count,
                    "费用写入任务已销毁，仍有未落库费用"
                );
            }
        }
    }
}

fn queue_error() -> WorkerTaskError {
    WorkerTaskError::safe("client budget settlement queue is unavailable")
}
