//! 验证调度规则、有界排队、权限复查与租约释放

use super::affinity::session_request;
use crate::support::{
    Fixture, context_with_policy, context_with_request, context_with_scope, request,
};
use futures::{TryStreamExt, future::BoxFuture};
use gateway_core::{
    account::{
        AccountModelAccess, AccountModelAccessMode, AccountSelectionPolicy, RotationStrategy,
    },
    concurrency::{ConcurrencyQueuePolicy, ConcurrencyWaitBudget},
    engine::{
        ModelRequestId, RequestAttemptContext,
        policy::{
            AccountScheduleDecision, AccountScheduleInput, AccountScheduleRule, ModelRouteDecision,
            ModelRouteInput, RequestPolicyContext, RequestPolicyFault, RequestPolicyPlan,
        },
        provider::{Provider, ProviderStream},
    },
    error::{ProviderError, ProviderErrorKind},
    lifecycle::CancellationToken,
    policy::ClientApiKeyId,
    routing::extensions::{ExtensionSetId, ExtensionSetLease, ExtensionSetReference},
    upstream::UpstreamSendState,
};
use serde_json::json;
use std::{num::NonZeroU32, sync::Arc, time::Duration};
use tokio::sync::Notify;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header, path},
};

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
enum Scheduler {
    Fault,
    Filter,
    Delay,
    Mixed,
    Hold(Arc<Notify>),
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
        let delay = |account_id| AccountScheduleRule::Delay {
            account_id,
            delay_ms: NonZeroU32::new(250).unwrap(),
        };
        let rules = match self {
            Self::Fault => return Box::pin(async { Err(RequestPolicyFault) }),
            Self::Filter => ids
                .map(|account_id| AccountScheduleRule::Exclude { account_id })
                .collect(),
            Self::Delay => ids.map(delay).collect(),
            Self::Mixed => ids
                .filter_map(|account_id| match account_id.as_str() {
                    "acct_fixture" => Some(AccountScheduleRule::Exclude { account_id }),
                    "acct_standby" => Some(delay(account_id)),
                    _ => None,
                })
                .collect(),
            Self::Hold(resume) => {
                let resume = resume.clone();
                return Box::pin(async move {
                    resume.notified().await;
                    Ok(AccountScheduleDecision::Delegate { rules: vec![] })
                });
            }
        };
        Box::pin(async move { Ok(AccountScheduleDecision::Delegate { rules }) })
    }
}

fn scheduled_attempt(schedule: Scheduler) -> RequestAttemptContext {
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
async fn mixed_rules_acquire_and_send_only_on_the_immediately_available_account() {
    let upstream = MockServer::start().await;
    Mock::given(path("/v1alpha:generateContent"))
        .and(header("authorization", "Bearer third-access"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"candidates":[{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}]}),
        ))
        .expect(1)
        .mount(&upstream)
        .await;
    let fixture = Fixture::with_accounts(&upstream.uri(), &["fixture", "standby", "third"]);
    let ctx = context_with_scope(
        scheduled_attempt(Scheduler::Mixed),
        AccountSelectionPolicy::new(RotationStrategy::RoundRobin, NonZeroU32::MIN),
        CancellationToken::new(),
        fixture.store.account_scope(),
    );
    let stream = fixture
        .provider
        .clone()
        .execute(request(false), ctx)
        .await
        .unwrap();
    let selected = stream.metadata().provider_account_id();
    assert_eq!(selected.as_str(), "acct_third");
    assert_eq!(
        fixture.store.lease_attempts.lock().unwrap().as_slice(),
        std::slice::from_ref(selected)
    );
    stream.try_collect::<Vec<_>>().await.unwrap();
    upstream.verify().await;
    assert_eq!(fixture.store.active_leases(), 0);
}

#[tokio::test]
async fn queued_request_uses_the_renewed_credential_and_catalog_revision() {
    let upstream = MockServer::start().await;
    Mock::given(path("/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token":"renewed", "token_type":"Bearer", "expires_in":3600,
            "scope":"email fixture-resource"
        })))
        .expect(1)
        .mount(&upstream)
        .await;
    Mock::given(path("/v1alpha:generateContent"))
        .and(header("authorization", "Bearer renewed"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"candidates":[{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}]}),
        ))
        .expect(1)
        .mount(&upstream)
        .await;
    let fixture = Fixture::new(&upstream.uri());
    let attempt = || {
        acquire(
            &fixture,
            1,
            Duration::from_secs(3),
            Default::default(),
            CancellationToken::new(),
        )
    };
    let holder = attempt().await.unwrap();
    let waiting = attempt();
    tokio::pin!(waiting);
    assert!(futures::poll!(&mut waiting).is_pending());
    let prior = fixture.store.primary().loaded.lock().unwrap().clone();
    let renewed = fixture.credentials.refresh_due(&prior).await.unwrap();
    assert_ne!(renewed, prior.account.revision());
    drop(holder);
    let stream = waiting.await.unwrap();
    assert_eq!(stream.metadata().credential_revision(), Some(renewed));
    assert_eq!(fixture.store.lease_attempts.lock().unwrap().len(), 2);
    stream.try_collect::<Vec<_>>().await.unwrap();
    upstream.verify().await;
    assert_eq!(fixture.store.active_leases(), 0);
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
    let attempt = scheduled_attempt(Scheduler::Delay);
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
    assert!(fixture.store.lease_attempts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn revoking_model_access_during_policy_evaluation_prevents_session_commit() {
    let upstream = MockServer::start().await;
    let fixture = Fixture::new(&upstream.uri());
    let resume = Arc::new(Notify::new());
    let attempt = scheduled_attempt(Scheduler::Hold(resume.clone()));
    let pending = fixture.provider.clone().execute(
        session_request(
            gateway_protocol::genai::GENAI_PROTOCOL,
            json!({"contents":[]}),
            json!({"headers":{"x-http-session-id":"session-a"}}),
        ),
        context_with_request(attempt, CancellationToken::new()),
    );
    tokio::pin!(pending);
    assert!(futures::poll!(&mut pending).is_pending());
    {
        let mut loaded = fixture.store.primary().loaded.lock().unwrap();
        let access = AccountModelAccess::new(
            AccountModelAccessMode::Denylist,
            vec!["fixture-model".into()],
        )
        .unwrap();
        loaded.account = loaded.account.clone().with_model_access(access);
    }
    resume.notify_one();
    let error = pending.await.err().unwrap();
    assert_eq!(error.kind(), ProviderErrorKind::NoEligibleAccount);
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
    assert_eq!(fixture.store.active_leases(), 0);
    assert!(fixture.store.bindings.lock().unwrap().is_empty());
    assert!(upstream.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn scheduler_failure_stops_before_admission_and_prohibits_provider_fallback() {
    let upstream = MockServer::start().await;
    let fixture = Fixture::new(&upstream.uri());
    let error = fixture
        .provider
        .clone()
        .execute(
            request(false),
            context_with_request(
                scheduled_attempt(Scheduler::Fault),
                CancellationToken::new(),
            ),
        )
        .await
        .err()
        .unwrap();

    assert_eq!(
        error.kind(),
        ProviderErrorKind::ProviderInfrastructureUnavailable
    );
    assert!(error.retry_is_prohibited());
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
    assert_eq!(
        error.diagnostic().unwrap().code(),
        Some("account_policy_unavailable")
    );
    assert!(fixture.store.lease_attempts.lock().unwrap().is_empty());
    assert!(fixture.store.bindings.lock().unwrap().is_empty());
    assert!(upstream.received_requests().await.unwrap().is_empty());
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
    let attempt = scheduled_attempt(Scheduler::Filter);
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
    assert_eq!(fixture.store.lease_attempts.lock().unwrap().len(), 1);
    assert_eq!(fixture.store.active_leases(), 0);
}
