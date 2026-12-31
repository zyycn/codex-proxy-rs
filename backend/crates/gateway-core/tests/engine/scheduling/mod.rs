//! 统一调度测试使用真实账号队列，按场景控制平台快照、调度决定与租约回包

mod executor;

use std::{
    num::NonZeroU32,
    sync::{Arc, Mutex},
    time::Duration,
    vec::IntoIter,
};

use futures::{channel::oneshot, future::BoxFuture};
use gateway_core::{
    account::{
        AccountCandidate, AccountEligibilityPolicy, AccountRuntimeSignals, AccountSelection,
        AccountSelectionContext, AccountSelectionPolicy, CredentialRevision, CredentialState,
        ProviderAccount, ProviderAccountId, QuotaState, RotationStrategy,
    },
    concurrency::{ConcurrencyQueuePolicy, ConcurrencyWaitBudget, ConcurrencyWaitQueue},
    engine::{
        ModelRequestId,
        policy::{
            AccountScheduleDecision, AccountScheduleInput, ModelRouteDecision, ModelRouteInput,
            RequestPolicyContext, RequestPolicyFault, RequestPolicyPlan,
        },
        scheduling::{Admission, ScheduleAdapter, ScheduleInput, Scope, Snapshot},
    },
    lifecycle::CancellationToken,
    policy::ClientApiKeyId,
    provider_ports::{
        ProviderConcurrencyPool, ProviderLeaseAcquisition, ProviderLeasePort, ProviderLeaseRequest,
        ProviderSchedulingState, ProviderStoreError,
    },
    routing::{
        ProviderKind,
        extensions::{ExtensionSetId, ExtensionSetLease, ExtensionSetReference},
    },
};

fn id(name: &str) -> ProviderAccountId {
    ProviderAccountId::new(format!("acct_{name}")).unwrap()
}

struct Pool {
    provider: ProviderKind,
    policy: AccountSelectionPolicy,
    queue: ConcurrencyWaitQueue<ProviderAccountId>,
    budget: ConcurrencyWaitBudget,
    cancellation: CancellationToken,
    replies: Mutex<IntoIter<ProviderLeaseAcquisition>>,
    attempts: Mutex<Vec<ProviderAccountId>>,
}

impl Pool {
    fn new(replies: Vec<ProviderLeaseAcquisition>) -> Self {
        Self {
            provider: ProviderKind::new("openai").unwrap(),
            policy: AccountSelectionPolicy::new(RotationStrategy::Sticky, NonZeroU32::MIN)
                .with_queue(ConcurrencyQueuePolicy {
                    max_waiting: 1,
                    timeout: Duration::from_secs(5),
                }),
            queue: Default::default(),
            budget: Default::default(),
            cancellation: CancellationToken::new(),
            replies: Mutex::new(replies.into_iter()),
            attempts: Mutex::default(),
        }
    }

    fn input(&self) -> ScheduleInput<'_> {
        ScheduleInput {
            provider: &self.provider,
            model: Some("test-model"),
            attempt: None,
            attempt_index: NonZeroU32::MIN,
            policy: self.policy,
            request_policy: None,
            leases: self,
            queue: &self.queue,
            budget: &self.budget,
            queue_policy: self.policy.queue_policy(),
            priority: Default::default(),
            pool: ProviderConcurrencyPool::Shared,
            metadata: None,
            deadline: Default::default(),
            cancellation: &self.cancellation,
            periodic_recheck: true,
            allow_reselect: true,
            prior_rejection: None,
        }
    }

    fn snapshot(&self, accounts: &[(&str, u32)]) -> Snapshot<Step> {
        let candidates = accounts
            .iter()
            .map(|&(name, in_flight)| AccountCandidate {
                inherited_concurrency: None,
                planned_weekly_reset: None,
                account: ProviderAccount::new(
                    id(name),
                    self.provider.clone(),
                    name.into(),
                    None,
                    "test".into(),
                    CredentialRevision::new(1).unwrap(),
                    None,
                )
                .with_account_facts(
                    true,
                    CredentialState::Ready,
                    QuotaState::unknown(),
                    None,
                    None,
                ),
                signals: AccountRuntimeSignals {
                    in_flight,
                    recent_requests: 0,
                    last_started_at: None,
                    quota_reset_at: None,
                    shift_usage: None,
                    quota_reset_windows: None,
                    quota_remaining_rank: None,
                    cooldown: None,
                    failure_rate_basis_points: None,
                    first_output_latency_ms: None,
                },
            })
            .collect();
        Snapshot {
            candidates,
            context: AccountSelectionContext::new(self.policy, AccountEligibilityPolicy::Enforce),
            ownership: Default::default(),
            state: Step::Admit,
            queued_only: None,
            projected: None,
        }
    }
}

impl ProviderLeasePort for Pool {
    fn load_state<'a>(
        &'a self,
        _: &'a ClientApiKeyId,
        _: &'a ProviderKind,
        _: &'a [ProviderAccountId],
        _: ProviderConcurrencyPool,
    ) -> BoxFuture<'a, Result<ProviderSchedulingState, ProviderStoreError>> {
        unreachable!("平台快照已提供账号运行信号")
    }

    fn try_acquire(
        &self,
        request: ProviderLeaseRequest,
    ) -> BoxFuture<'_, Result<ProviderLeaseAcquisition, ProviderStoreError>> {
        let ProviderLeaseRequest::Scheduling(request) = request else {
            panic!("调度只能申请账号租约")
        };
        self.attempts
            .lock()
            .unwrap()
            .push(request.account_id().clone());
        let reply = self.replies.lock().unwrap().next().expect("意外的租约申请");
        Box::pin(async move { Ok(reply) })
    }
}

enum Step {
    Admit,
    Stale,
    Conflict,
    PendingCommit(oneshot::Sender<()>),
}

struct Adapter<F>(F);

impl<F> ScheduleAdapter for Adapter<F>
where
    F: FnMut(Scope<'_>) -> Snapshot<Step> + Send,
{
    type State = Step;
    type Prepared = ProviderAccountId;
    type Output = ProviderAccountId;
    type Error = ();

    async fn snapshot(&mut self, scope: Scope<'_>) -> Result<Snapshot<Step>, ()> {
        Ok((self.0)(scope))
    }

    async fn prepare(
        &mut self,
        state: &mut Step,
        _: &mut AccountSelectionContext,
        selection: AccountSelection<'_>,
    ) -> Result<Option<ProviderAccountId>, ()> {
        Ok((!matches!(state, Step::Stale)).then(|| selection.candidate().account.id().clone()))
    }

    async fn commit(
        &mut self,
        state: Step,
        prepared: ProviderAccountId,
        admission: Admission<'_>,
    ) -> Result<Option<ProviderAccountId>, ()> {
        assert_eq!(&prepared, admission.selection.candidate().account.id());
        match state {
            Step::Admit => Ok(Some(prepared)),
            Step::Conflict => Ok(None),
            Step::PendingCommit(started) => {
                started.send(()).unwrap();
                std::future::pending().await
            }
            Step::Stale => panic!("过期的准备结果不能提交"),
        }
    }

    fn unavailable(&self, _: &Snapshot<Step>) {}
    fn no_alternative(_: &()) -> bool {
        true
    }
}

#[derive(Debug)]
struct Scheduler {
    decisions: Mutex<IntoIter<AccountScheduleDecision>>,
    calls: Mutex<Vec<AccountScheduleInput>>,
}

impl Scheduler {
    fn new(decisions: Vec<AccountScheduleDecision>) -> Arc<Self> {
        Arc::new(Self {
            decisions: Mutex::new(decisions.into_iter()),
            calls: Mutex::default(),
        })
    }

    fn policy(self: &Arc<Self>) -> RequestPolicyContext {
        RequestPolicyContext::new(
            self.clone(),
            ExtensionSetReference::new(
                ExtensionSetId::new("scheduler-test".into()).unwrap(),
                self.clone(),
            ),
            ModelRequestId::new("req_scheduler").unwrap(),
            ClientApiKeyId::new("scheduler-key").unwrap(),
            vec![],
        )
    }
}

impl ExtensionSetLease for Scheduler {
    fn is_ready(&self) -> bool {
        true
    }
}

impl RequestPolicyPlan for Scheduler {
    fn route_model(
        &self,
        _: ModelRouteInput,
    ) -> BoxFuture<'static, Result<ModelRouteDecision, RequestPolicyFault>> {
        unreachable!("只执行账号调度")
    }

    fn schedule_account(
        &self,
        input: AccountScheduleInput,
    ) -> BoxFuture<'static, Result<AccountScheduleDecision, RequestPolicyFault>> {
        self.calls.lock().unwrap().push(input);
        let decision = self
            .decisions
            .lock()
            .unwrap()
            .next()
            .expect("意外的策略调用");
        Box::pin(async move { Ok(decision) })
    }
}
