//! 验证并发已满的账号参与有界排队，取消或超时后归还队位

use crate::support::{Fixture, context_with_policy, context_with_request, request};
use futures::future::BoxFuture;
use gateway_core::{
    account::{AccountSelectionPolicy, RotationStrategy},
    concurrency::{ConcurrencyQueuePolicy, ConcurrencyWaitBudget},
    engine::{
        ModelRequestId, RequestAttemptContext,
        policy::{
            AccountScheduleDecision, AccountScheduleInput, ModelRouteDecision, ModelRouteInput,
            RequestPolicyContext, RequestPolicyFault, RequestPolicyPlan,
        },
        provider::{Provider, ProviderStream},
    },
    error::{ProviderError, ProviderErrorKind},
    lifecycle::CancellationToken,
    policy::ClientApiKeyId,
    routing::extensions::{ExtensionSetId, ExtensionSetLease, ExtensionSetReference},
    upstream::UpstreamSendState,
};
use std::{num::NonZeroU32, sync::Arc, time::Duration};

async fn acquire(
    fixture: &Fixture,
    max_waiting: u32,
    timeout: Duration,
    budget: ConcurrencyWaitBudget,
    cancellation: CancellationToken,
) -> Result<ProviderStream, ProviderError> {
    let policy = AccountSelectionPolicy::new(RotationStrategy::Smart, NonZeroU32::MIN).with_queue(
        ConcurrencyQueuePolicy {
            max_waiting,
            timeout,
        },
    );
    let attempt = RequestAttemptContext::new(
        ModelRequestId::new("req_fixture").unwrap(),
        ClientApiKeyId::new("key_fixture").unwrap(),
    )
    .with_concurrency_wait_budget(budget);
    fixture
        .provider
        .clone()
        .execute(
            request(false),
            context_with_policy(attempt, policy, cancellation),
        )
        .await
}

#[tokio::test]
async fn saturated_account_reports_capacity_and_releases_cancelled_queue_position() {
    let fixture = Fixture::new("http://127.0.0.1:1");
    let attempt = |max_waiting, cancellation| {
        acquire(
            &fixture,
            max_waiting,
            Duration::from_secs(2),
            Default::default(),
            cancellation,
        )
    };
    let holder = attempt(0, CancellationToken::new()).await.unwrap();
    let error = attempt(0, CancellationToken::new()).await.err().unwrap();
    assert_eq!(error.kind(), ProviderErrorKind::AccountCapacityUnavailable);
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);

    let cancelled = CancellationToken::new();
    let waiter = attempt(1, cancelled.clone());
    tokio::pin!(waiter);
    assert!(futures::poll!(&mut waiter).is_pending());
    let full = attempt(1, CancellationToken::new()).await.err().unwrap();
    assert_eq!(full.kind(), ProviderErrorKind::ConcurrencyQueueFull);
    cancelled.cancel();
    assert_eq!(
        waiter.await.err().unwrap().kind(),
        ProviderErrorKind::Cancelled
    );

    let next = attempt(1, CancellationToken::new());
    tokio::pin!(next);
    assert!(futures::poll!(&mut next).is_pending());
    drop(holder);
    let newcomer = attempt(0, CancellationToken::new()).await.err().unwrap();
    assert_eq!(
        newcomer.kind(),
        ProviderErrorKind::AccountCapacityUnavailable
    );
    let stream = next.await.unwrap();
    let observation = stream.metadata().selection_observation().unwrap();
    assert!(observation.account_selection_wait_ms() > 0);
    let capacity = observation.capacity().unwrap();
    assert_eq!((capacity.used_slots(), capacity.total_slots()), (1, 1));
}

#[tokio::test]
async fn repeated_selection_uses_the_original_account_wait_deadline() {
    let fixture = Fixture::new("http://127.0.0.1:1");
    let holder = acquire(
        &fixture,
        0,
        Duration::ZERO,
        Default::default(),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let budget = ConcurrencyWaitBudget::default();
    let queued = |duration| {
        acquire(
            &fixture,
            1,
            duration,
            budget.clone(),
            CancellationToken::new(),
        )
    };
    let first = queued(Duration::from_millis(15)).await.err().unwrap();
    assert_eq!(first.kind(), ProviderErrorKind::ConcurrencyQueueTimeout);
    let second = tokio::time::timeout(Duration::from_secs(1), queued(Duration::from_secs(30)))
        .await
        .expect("an expired wait budget cannot restart")
        .err()
        .unwrap();
    assert_eq!(second.kind(), ProviderErrorKind::ConcurrencyQueueTimeout);
    drop(holder);
}

#[derive(Debug)]
enum ScheduleAll {
    Filter,
    Delay,
}

impl ExtensionSetLease for ScheduleAll {
    fn is_ready(&self) -> bool {
        true
    }
}

impl RequestPolicyPlan for ScheduleAll {
    fn route_model(
        &self,
        _: ModelRouteInput,
    ) -> BoxFuture<'static, Result<ModelRouteDecision, RequestPolicyFault>> {
        unreachable!("unused routing hook")
    }

    fn schedule_account(
        &self,
        input: AccountScheduleInput,
    ) -> BoxFuture<'static, Result<AccountScheduleDecision, RequestPolicyFault>> {
        let ids = input
            .candidates()
            .iter()
            .map(|candidate| candidate.account_id().clone());
        let decision = match self {
            Self::Filter => AccountScheduleDecision::DelegateFiltered(ids.collect()),
            Self::Delay => AccountScheduleDecision::DelegateDelayed(
                ids.map(|id| (id, NonZeroU32::new(30).unwrap())).collect(),
            ),
        };
        Box::pin(async move { Ok(decision) })
    }
}

fn scheduled_attempt(schedule: ScheduleAll) -> RequestAttemptContext {
    let scheduler = Arc::new(schedule);
    let id = ModelRequestId::new("req_fixture").unwrap();
    let key = ClientApiKeyId::new("key_fixture").unwrap();
    let policy = RequestPolicyContext::new(
        scheduler.clone(),
        ExtensionSetReference::new(ExtensionSetId::new("fixture".into()).unwrap(), scheduler),
        id.clone(),
        key.clone(),
        vec![],
    );
    RequestAttemptContext::new(id, key).with_request_policy(Some(policy))
}

#[tokio::test]
async fn delayed_account_rechecks_model_access_before_acquiring_a_lease() {
    let fixture = Fixture::new("http://127.0.0.1:1");
    let policy = AccountSelectionPolicy::new(RotationStrategy::Smart, NonZeroU32::MIN).with_queue(
        ConcurrencyQueuePolicy {
            max_waiting: 1,
            timeout: Duration::from_secs(2),
        },
    );
    let attempt = scheduled_attempt(ScheduleAll::Delay);
    let waiter = fixture.provider.clone().execute(
        request(false),
        context_with_policy(attempt, policy, CancellationToken::new()),
    );
    tokio::pin!(waiter);
    assert!(futures::poll!(&mut waiter).is_pending());
    fixture.store.primary().catalog.lock().unwrap().take();
    let error = waiter.await.err().unwrap();
    assert_eq!(error.kind(), ProviderErrorKind::NoEligibleAccount);
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
}

#[tokio::test]
async fn policy_filtering_a_busy_account_returns_the_policy_diagnostic() {
    let fixture = Fixture::new("http://127.0.0.1:1");
    let holder = acquire(
        &fixture,
        0,
        Duration::ZERO,
        Default::default(),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let attempt = scheduled_attempt(ScheduleAll::Filter);
    let error = fixture
        .provider
        .clone()
        .execute(
            request(false),
            context_with_request(attempt, CancellationToken::new()),
        )
        .await
        .err()
        .unwrap();
    assert_eq!(error.kind(), ProviderErrorKind::RequestPolicyDenied);
    assert_eq!(
        error.diagnostic().unwrap().code(),
        Some("account_policy_filtered")
    );
    drop(holder);
}

#[tokio::test]
async fn wakeup_rechecks_model_access_before_issuing_a_lease() {
    let fixture = Fixture::new("http://127.0.0.1:1");
    let attempt = |max_waiting| {
        acquire(
            &fixture,
            max_waiting,
            Duration::from_secs(2),
            Default::default(),
            CancellationToken::new(),
        )
    };
    let holder = attempt(0).await.unwrap();
    let waiter = attempt(1);
    tokio::pin!(waiter);
    assert!(futures::poll!(&mut waiter).is_pending());
    fixture.store.primary().catalog.lock().unwrap().take();
    drop(holder);
    let error = waiter.await.err().unwrap();
    assert_eq!(error.kind(), ProviderErrorKind::NoEligibleAccount);
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
}
