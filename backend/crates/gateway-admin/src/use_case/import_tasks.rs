//! 导入凭据只留在接收进程，进度、停止、准入与执行权通过共享事务确认

use std::{collections::VecDeque, panic::AssertUnwindSafe, sync::Arc, time::Duration};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures::{FutureExt as _, StreamExt as _, future::BoxFuture, stream::FuturesUnordered};
use gateway_core::task::{
    DaemonRestartPolicy, DaemonTask, WorkerContribution, WorkerDaemonContext, WorkerId, WorkerKind,
    WorkerRegistration, WorkerRunnable, WorkerTaskError,
};
use tokio::sync::{Mutex, Notify};
use uuid::Uuid;

use super::credentials::CredentialsService;
use crate::{
    model::{
        AdminError, AdminErrorKind, MutationContext,
        import_tasks::{
            ImportItemStatus, ImportTaskClaim, ImportTaskCounts, ImportTaskDetail, ImportTaskInput,
            ImportTaskItem, ImportTaskSummary, MAX_IMPORT_TASK_ITEMS, SubmitImportTask,
        },
    },
    ports::import_tasks::{ImportTaskRecord, ImportTaskScope, ImportTaskStore},
};

const CONCURRENCY: usize = 3;
const MAX_ACTIVE_TASKS: usize = 8;
const MAX_RETAINED_TASKS: usize = 100;
const LEASE: chrono::Duration = chrono::Duration::seconds(90);
const UNKNOWN_RESULT: &str = "导入结果未知，重新导入前请核对账号列表";

#[async_trait]
pub trait ImportTasksService: Send + Sync {
    async fn submit(&self, command: SubmitImportTask) -> Result<ImportTaskSummary, AdminError>;
    async fn list(&self, context: &MutationContext) -> Result<Vec<ImportTaskSummary>, AdminError>;
    async fn detail(
        &self,
        context: &MutationContext,
        task_id: Uuid,
    ) -> Result<ImportTaskDetail, AdminError>;
    async fn stop(
        &self,
        context: &MutationContext,
        task_id: Uuid,
    ) -> Result<ImportTaskDetail, AdminError>;
}

impl ImportTaskRecord {
    fn summary(&self) -> ImportTaskSummary {
        let mut counts = ImportTaskCounts::default();
        for item in &self.items {
            match item.status {
                ImportItemStatus::Pending => counts.pending += 1,
                ImportItemStatus::Running => counts.running += 1,
                ImportItemStatus::Succeeded => counts.succeeded += 1,
                ImportItemStatus::Failed => counts.failed += 1,
                ImportItemStatus::Unknown => counts.unknown += 1,
                ImportItemStatus::Skipped => counts.skipped += 1,
            }
            counts.imported_accounts += item.account_ids.len();
        }
        ImportTaskSummary {
            task_id: self.task_id,
            created_at: self.created_at,
            finished_at: self.finished_at,
            stop_requested: self.stop_requested,
            total: self.items.len(),
            counts,
        }
    }

    fn detail(&self) -> ImportTaskDetail {
        ImportTaskDetail {
            summary: self.summary(),
            items: self.items.clone(),
        }
    }

    fn finish_if_done(&mut self, now: DateTime<Utc>) {
        if self.finished_at.is_none()
            && self.items.iter().all(|item| {
                !matches!(
                    item.status,
                    ImportItemStatus::Pending | ImportItemStatus::Running
                )
            })
        {
            self.finished_at = Some(now);
        }
    }

    fn stop(&mut self, now: DateTime<Utc>) {
        if self.finished_at.is_some() {
            return;
        }
        self.stop_requested = true;
        for item in &mut self.items {
            if item.status == ImportItemStatus::Pending {
                item.status = ImportItemStatus::Skipped;
            }
        }
        self.finish_if_done(now);
    }

    fn expire(&mut self, now: DateTime<Utc>) {
        if self.finished_at.is_some() || self.lease_until > now {
            return;
        }
        self.generation += 1;
        for item in &mut self.items {
            match item.status {
                ImportItemStatus::Pending => item.status = ImportItemStatus::Skipped,
                ImportItemStatus::Running => {
                    item.status = ImportItemStatus::Unknown;
                    item.message = Some(UNKNOWN_RESULT.to_owned());
                }
                _ => {}
            }
        }
        self.finish_if_done(now);
    }
}

struct PendingTask {
    id: Uuid,
    inputs: Vec<Option<ImportTaskInput>>,
}

#[derive(Default)]
struct LocalQueue {
    tasks: VecDeque<PendingTask>,
    shutting_down: bool,
}

pub(crate) struct DefaultImportTasksService {
    queue: Mutex<LocalQueue>,
    notify: Notify,
    credentials: Arc<CredentialsService>,
    store: Arc<dyn ImportTaskStore>,
    instance_id: String,
}

impl DefaultImportTasksService {
    pub(crate) fn new(
        credentials: Arc<CredentialsService>,
        store: Arc<dyn ImportTaskStore>,
        instance_id: String,
    ) -> Arc<Self> {
        Arc::new(Self {
            queue: Mutex::default(),
            notify: Notify::new(),
            credentials,
            store,
            instance_id,
        })
    }

    async fn access<T: Send>(
        &self,
        scope: ImportTaskScope,
        mut edit: impl FnMut(&mut Vec<ImportTaskRecord>, DateTime<Utc>) -> Result<T, AdminError> + Send,
    ) -> Result<T, AdminError> {
        let mut result = None;
        self.store
            .transact(scope, &mut |tasks, now| {
                for task in &mut *tasks {
                    task.expire(now);
                }
                result = Some(edit(tasks, now)?);
                Ok(())
            })
            .await?;
        result.ok_or_else(|| AdminError::internal("导入任务事务未执行"))
    }

    async fn read_task(
        &self,
        context: &MutationContext,
        id: Uuid,
        stop: bool,
    ) -> Result<ImportTaskDetail, AdminError> {
        let detail = self
            .access(ImportTaskScope::Task(id), |tasks, now| {
                let task = tasks
                    .iter_mut()
                    .find(|task| task.task_id == id && task.actor == context.actor)
                    .ok_or_else(|| AdminError::not_found("导入任务不存在或已过期"))?;
                if stop {
                    task.stop(now);
                }
                Ok(task.detail())
            })
            .await?;
        if stop {
            self.notify.notify_one();
        }
        Ok(detail)
    }

    /// 在共享事务中轮转本地任务，先写入 running，提交成功后才能取走原文
    async fn claim(
        &self,
        shutdown: bool,
        local_running: usize,
    ) -> Result<Vec<(ImportTaskClaim, ImportTaskInput)>, AdminError> {
        let mut queue = self.queue.lock().await;
        queue.shutting_down |= shutdown;
        let (claims, live) = self
            .access(ImportTaskScope::Active, |tasks, now| {
                let mut available = CONCURRENCY.saturating_sub(
                    tasks
                        .iter()
                        .map(|task| task.summary().counts.running)
                        .sum::<usize>()
                        .max(local_running),
                );
                let mut live = Vec::new();
                let mut ready = VecDeque::new();
                for local in &queue.tasks {
                    let Some(task) = tasks.iter_mut().find(|task| {
                        task.task_id == local.id
                            && task.lease_owner == self.instance_id
                            && task.finished_at.is_none()
                    }) else {
                        continue;
                    };
                    if queue.shutting_down {
                        task.stop(now);
                    }
                    if task.finished_at.is_some() {
                        continue;
                    }
                    if task.lease_until <= now + LEASE * 2 / 3 {
                        task.lease_until = now + LEASE;
                    }
                    live.push((task.task_id, task.stop_requested));
                    if !task.stop_requested {
                        ready.push_back(local.id);
                    }
                }
                let mut claims = Vec::new();
                while available > 0
                    && let Some(id) = ready.pop_front()
                {
                    let Some(task) = tasks.iter_mut().find(|task| task.task_id == id) else {
                        continue;
                    };
                    let Some(index) = task
                        .items
                        .iter()
                        .position(|item| item.status == ImportItemStatus::Pending)
                    else {
                        continue;
                    };
                    task.items[index].status = ImportItemStatus::Running;
                    claims.push(ImportTaskClaim {
                        task_id: id,
                        index,
                        owner: self.instance_id.clone(),
                        generation: task.generation,
                    });
                    ready.push_back(id);
                    available -= 1;
                }
                Ok((claims, live))
            })
            .await?;
        queue.tasks.retain_mut(|task| {
            let Some((_, stopped)) = live.iter().find(|(id, _)| *id == task.id) else {
                return false;
            };
            if *stopped {
                task.inputs.clear();
            }
            true
        });
        let mut work = Vec::new();
        for claim in claims {
            if let Some(index) = queue.tasks.iter().position(|task| task.id == claim.task_id)
                && let Some(mut task) = queue.tasks.remove(index)
            {
                if let Some(input) = task.inputs[claim.index].take() {
                    work.push((claim, input));
                }
                queue.tasks.push_back(task);
            }
        }
        Ok(work)
    }

    async fn execute(
        &self,
        claim: ImportTaskClaim,
        input: ImportTaskInput,
    ) -> Result<(), AdminError> {
        let operation = async {
            self.credentials
                .for_provider(&input.provider)?
                .import_with_task(input.command, Some(claim.clone()))
                .await
        };
        let result = AssertUnwindSafe(operation)
            .catch_unwind()
            .await
            .map_err(|_| ());
        self.access(ImportTaskScope::Task(claim.task_id), |tasks, now| {
            let Some(task) = tasks.iter_mut().find(|task| {
                task.task_id == claim.task_id
                    && task.lease_owner == claim.owner
                    && task.generation == claim.generation
                    && task.finished_at.is_none()
            }) else {
                return Ok(());
            };
            let item = &mut task.items[claim.index];
            // 账号事务可能已写入成功，即使发布或返回确认失败也不能降级结果
            if item.status != ImportItemStatus::Running {
                return Ok(());
            }
            match &result {
                Ok(Ok(result)) => {
                    item.status = ImportItemStatus::Succeeded;
                    item.account_ids.clone_from(&result.credential_ids);
                }
                Ok(Err(error)) => {
                    item.status = if matches!(
                        error.kind(),
                        AdminErrorKind::UpstreamResultUnknown
                            | AdminErrorKind::Internal
                            | AdminErrorKind::Unavailable
                    ) {
                        ImportItemStatus::Unknown
                    } else {
                        ImportItemStatus::Failed
                    };
                    item.message = Some(error.message().to_owned());
                }
                Err(_) => {
                    item.status = ImportItemStatus::Unknown;
                    item.message = Some(UNKNOWN_RESULT.to_owned());
                }
            }
            task.finish_if_done(now);
            Ok(())
        })
        .await
    }
}

#[async_trait]
impl ImportTasksService for DefaultImportTasksService {
    async fn submit(&self, command: SubmitImportTask) -> Result<ImportTaskSummary, AdminError> {
        if command.items.is_empty()
            || command.items.len() > MAX_IMPORT_TASK_ITEMS
            || command.items.iter().any(|item| {
                self.credentials.for_provider(&item.provider).is_err()
                    || item.command.context.actor != command.context.actor
            })
        {
            return Err(AdminError::invalid("导入任务需包含 1–200 条有效输入"));
        }
        let mut queue = self.queue.lock().await;
        let id = Uuid::now_v7();
        let summary = self
            .access(ImportTaskScope::Retained, |tasks, now| {
                if let Some(existing) = tasks.iter().find(|task| {
                    task.actor == command.context.actor
                        && task.submission_id == command.submission_id
                }) {
                    return if existing.fingerprint == command.fingerprint {
                        Ok(existing.summary())
                    } else {
                        Err(AdminError::conflict("提交标识已用于其他导入内容"))
                    };
                }
                if queue.shutting_down {
                    return Err(AdminError::unavailable("服务正在关闭，暂不接受导入任务"));
                }
                if tasks
                    .iter()
                    .filter(|task| task.finished_at.is_none())
                    .count()
                    >= MAX_ACTIVE_TASKS
                    || tasks.len() >= MAX_RETAINED_TASKS
                {
                    return Err(AdminError::new(
                        AdminErrorKind::RateLimited,
                        "导入任务已满，请稍后再试",
                    ));
                }
                let task = ImportTaskRecord {
                    task_id: id,
                    submission_id: command.submission_id,
                    fingerprint: command.fingerprint,
                    actor: command.context.actor.clone(),
                    created_at: now,
                    finished_at: None,
                    stop_requested: false,
                    lease_owner: self.instance_id.clone(),
                    generation: 1,
                    lease_until: now + LEASE,
                    items: command
                        .items
                        .iter()
                        .enumerate()
                        .map(|(index, input)| ImportTaskItem {
                            index: index + 1,
                            provider: input.provider.clone(),
                            status: ImportItemStatus::Pending,
                            account_ids: Vec::new(),
                            message: None,
                        })
                        .collect(),
                };
                let summary = task.summary();
                tasks.push(task);
                Ok(summary)
            })
            .await?;
        if summary.task_id == id {
            queue.tasks.push_back(PendingTask {
                id,
                inputs: command.items.into_iter().map(Some).collect(),
            });
            self.notify.notify_one();
        }
        Ok(summary)
    }

    async fn list(&self, context: &MutationContext) -> Result<Vec<ImportTaskSummary>, AdminError> {
        self.access(ImportTaskScope::Retained, |tasks, _| {
            let mut summaries: Vec<_> = tasks
                .iter()
                .filter(|task| task.actor == context.actor)
                .map(ImportTaskRecord::summary)
                .collect();
            summaries.sort_by_key(|task| std::cmp::Reverse(task.task_id));
            Ok(summaries)
        })
        .await
    }

    async fn detail(
        &self,
        context: &MutationContext,
        task_id: Uuid,
    ) -> Result<ImportTaskDetail, AdminError> {
        self.read_task(context, task_id, false).await
    }

    async fn stop(
        &self,
        context: &MutationContext,
        task_id: Uuid,
    ) -> Result<ImportTaskDetail, AdminError> {
        self.read_task(context, task_id, true).await
    }
}

pub(crate) struct ImportTaskWorker(pub Arc<DefaultImportTasksService>);

impl ImportTaskWorker {
    pub(crate) fn into_worker(self) -> Result<WorkerContribution, AdminError> {
        let id = WorkerId::try_new(WorkerKind::AccountImport, "admin")
            .map_err(|_| AdminError::internal("导入 Worker ID 不合法"))?;
        let restart = DaemonRestartPolicy::try_new(Duration::from_secs(1), Duration::from_secs(60))
            .map_err(|_| AdminError::internal("导入 Worker 重启策略不合法"))?;
        let registration = WorkerRegistration::try_new(
            id,
            WorkerRunnable::Daemon {
                restart,
                task: Box::new(self),
            },
        )
        .map_err(|_| AdminError::internal("导入 Worker 注册信息不合法"))?;
        Ok(WorkerContribution::Registration(registration))
    }
}

impl DaemonTask for ImportTaskWorker {
    fn run(&self, context: WorkerDaemonContext) -> BoxFuture<'_, Result<(), WorkerTaskError>> {
        Box::pin(async move {
            let cancellation = context.cancellation();
            let mut active = FuturesUnordered::new();
            let cancelled = cancellation.cancelled();
            tokio::pin!(cancelled);
            let mut failure = None;
            loop {
                let stopping = cancellation.is_cancelled();
                match self.0.claim(stopping, active.len()).await {
                    Ok(items) => {
                        for (claim, input) in items {
                            active.push(self.0.execute(claim, input));
                        }
                        context.succeeded();
                    }
                    Err(error) => {
                        failure = Some(error);
                        break;
                    }
                }
                if stopping && active.is_empty() {
                    break;
                }
                let idle = self.0.queue.lock().await.tasks.is_empty();
                tokio::select! {
                    () = &mut cancelled, if !stopping => {},
                    Some(result) = active.next(), if !active.is_empty() => {
                        if let Err(error) = result {
                            failure = Some(error);
                            break;
                        }
                    }
                    () = self.0.notify.notified() => {},
                    () = tokio::time::sleep(Duration::from_secs(if idle { 30 } else { 1 })) => {},
                }
            }
            // 失败后本地队列不再续期，避免对结果不明的输入重复交换
            if let Some(error) = failure {
                self.0.queue.lock().await.tasks.clear();
                while active.next().await.is_some() {}
                return Err(
                    WorkerTaskError::safe("account import progress failed").with_source(error)
                );
            }
            Ok(())
        })
    }
}
