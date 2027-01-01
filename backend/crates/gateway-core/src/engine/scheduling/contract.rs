//! 平台提供候选和提交所需的私有材料，执行器持有等待位置与账号租约

use std::{num::NonZeroU32, sync::Arc, time::Duration};

use crate::{
    account::{
        AccountCandidate, AccountCapacitySnapshot, AccountSelection, AccountSelectionContext,
        AccountSelectionPolicy, ProviderAccountId,
    },
    concurrency::{
        ConcurrencyQueuePolicy, ConcurrencyWaitBudget, ConcurrencyWaitQueue, QueueRejection,
        WaitPriority,
    },
    engine::{
        AttemptContext,
        policy::{AccountPolicyError, RequestPolicyContext},
    },
    error::ProviderError,
    identity::ProviderKind,
    lifecycle::{CancellationToken, Deadline},
    provider_ports::{
        ProviderConcurrencyPool, ProviderLeaseGuard, ProviderLeaseMetadata, ProviderLeasePort,
        ProviderStoreError,
    },
};

pub struct ScheduleInput<'a> {
    pub provider: &'a ProviderKind,
    pub model: Option<&'a str>,
    pub attempt: Option<&'a AttemptContext>,
    pub attempt_index: NonZeroU32,
    pub policy: AccountSelectionPolicy,
    pub request_policy: Option<&'a RequestPolicyContext>,
    pub leases: &'a dyn ProviderLeasePort,
    pub queue: &'a ConcurrencyWaitQueue<ProviderAccountId>,
    pub budget: &'a ConcurrencyWaitBudget,
    pub queue_policy: ConcurrencyQueuePolicy,
    pub priority: WaitPriority,
    pub pool: ProviderConcurrencyPool,
    pub metadata: Option<Arc<ProviderLeaseMetadata>>,
    pub deadline: Deadline,
    pub cancellation: &'a CancellationToken,
    pub periodic_recheck: bool,
    pub allow_reselect: bool,
    pub prior_rejection: Option<QueueRejection>,
}

impl<'a> ScheduleInput<'a> {
    #[must_use]
    pub fn from_attempt(
        attempt: &'a AttemptContext,
        provider: &'a ProviderKind,
        model: Option<&'a str>,
        leases: &'a dyn ProviderLeasePort,
        queue: &'a ConcurrencyWaitQueue<ProviderAccountId>,
    ) -> Self {
        Self {
            provider,
            model,
            leases,
            queue,
            attempt: Some(attempt),
            attempt_index: attempt.attempt_index(),
            policy: attempt.account_selection_policy(),
            request_policy: attempt.request_policy_context(),
            budget: attempt.concurrency_wait_budget(),
            queue_policy: attempt.account_selection_policy().queue_policy(),
            priority: WaitPriority::Normal,
            pool: ProviderConcurrencyPool::Shared,
            metadata: attempt.lease_metadata(),
            deadline: attempt.deadline(),
            cancellation: attempt.cancellation(),
            periodic_recheck: attempt.required_account().is_none(),
            allow_reselect: attempt.required_account().is_none(),
            prior_rejection: None,
        }
    }
}

#[derive(Clone, Copy)]
pub struct Scope<'a> {
    pub queued: Option<&'a ProviderAccountId>,
    pub full: bool,
    pub queue: ConcurrencyQueuePolicy,
    pub rejection: Option<QueueRejection>,
}

#[derive(Default)]
pub struct Ownership {
    pub bound: Option<ProviderAccountId>,
    pub pinned: Option<ProviderAccountId>,
    pub follow: Option<ProviderAccountId>,
}

pub struct Snapshot<S> {
    pub candidates: Vec<AccountCandidate>,
    pub context: AccountSelectionContext,
    pub ownership: Ownership,
    pub state: S,
    /// 仅复核指定账号的队位，恢复后再读全池
    pub queued_only: Option<ProviderAccountId>,
    /// 命中局部投影，未能直接准入时须展开全池
    pub projected: Option<ProviderAccountId>,
}

pub struct Admission<'a> {
    pub selection: AccountSelection<'a>,
    pub context: &'a AccountSelectionContext,
    pub rejection: Option<QueueRejection>,
    pub capacity: Option<AccountCapacitySnapshot>,
    pub elapsed: Duration,
}

pub struct Admitted<T> {
    pub value: T,
    pub guard: Box<dyn ProviderLeaseGuard>,
    pub elapsed: Duration,
}

#[derive(Debug)]
pub enum ScheduleError<E> {
    Platform(E),
    Policy(AccountPolicyError),
    Queue(QueueRejection),
    Capacity { retry_after: Option<Duration> },
    Store(ProviderStoreError),
    Admission(ProviderError),
    Cancelled,
    Timeout,
}

impl<E> From<QueueRejection> for ScheduleError<E> {
    fn from(reason: QueueRejection) -> Self {
        Self::Queue(reason)
    }
}

/// 快照可跨多次租约争用复用；准备或提交返回 None 表示必须重读，不能直接重放提交
pub trait ScheduleAdapter: Send {
    type State: Send;
    type Prepared: Send;
    type Output: Send;
    type Error: Send;

    fn snapshot(
        &mut self,
        scope: Scope<'_>,
    ) -> impl Future<Output = Result<Snapshot<Self::State>, Self::Error>> + Send;
    fn prepare(
        &mut self,
        state: &mut Self::State,
        context: &mut AccountSelectionContext,
        selection: AccountSelection<'_>,
    ) -> impl Future<Output = Result<Option<Self::Prepared>, Self::Error>> + Send;
    fn commit(
        &mut self,
        state: Self::State,
        prepared: Self::Prepared,
        admission: Admission<'_>,
    ) -> impl Future<Output = Result<Option<Self::Output>, Self::Error>> + Send;
    fn unavailable(&self, snapshot: &Snapshot<Self::State>) -> Self::Error;
    fn preferred_candidates<'s>(&self, _state: &'s Self::State) -> Option<&'s [ProviderAccountId]> {
        None
    }
    fn no_alternative(error: &Self::Error) -> bool;
    fn retry_after(&self, _snapshot: &Snapshot<Self::State>) -> Option<Duration> {
        None
    }

    fn busy(&mut self, _state: &mut Self::State, _account: &ProviderAccountId) {}
    fn queue_error(
        &self,
        _snapshot: &Snapshot<Self::State>,
        reason: QueueRejection,
    ) -> ScheduleError<Self::Error> {
        ScheduleError::Queue(reason)
    }
}
