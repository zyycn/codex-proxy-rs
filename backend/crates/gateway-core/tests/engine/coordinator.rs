//! 单行 `model_requests`、账号重试与下游提交屏障测试

use gateway_core::engine::probe::AccountProbeTarget;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::num::NonZeroU32;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use bytes::Bytes;
use futures::StreamExt;
use futures::channel::oneshot;
use futures::executor::block_on;

use gateway_core::account::FastMode;
use gateway_core::account::{AccountSelectionPolicy, ProviderAccountId, RotationStrategy};
use gateway_core::engine::client_retry::{ClientRetryKey, ClientRetryStore};
use gateway_core::engine::continuation::{
    ContinuationBinding, NativeContinuationPin, PreviousResponseId,
};
use gateway_core::engine::execution::gateway_error_from_engine;
use gateway_core::engine::provider::{
    Provider, ProviderCallMetadata, ProviderOrigin, ProviderRegistry, ProviderRequest,
    ProviderStream,
};
use gateway_core::engine::{
    AttemptContext, AttemptCoordinator, AttemptRecord, AttemptTransport, ClientReplayTrigger,
    CommitRequirement, ContinuationAttempt, EngineError, ExecutionOutcome, ExecutionStore,
    GatewayEngine, IntermediateFailure, ModelRequestFinalization, ModelRequestId, NewModelRequest,
    ProviderExecutionIdentity, RecoveryReport,
};
use gateway_core::error::{
    ClientVisibleUpstreamError, ClientVisibleUpstreamResponse, ContinuationFailure,
    ContinuationRecoveryDisposition, GatewayErrorKind, OpaqueUpstreamValue, ProviderError,
    ProviderErrorKind, RetryAfterLimitPolicy, StoreError, StoreErrorKind, TransientRetryPolicy,
};
use gateway_core::event::{
    ContentItem, ContentKind, GatewayEvent, ProtocolWireEvent, ProviderEvent,
    ProviderResponseHeader, ProviderResponseObservation, ProviderResponseTimings, ResponseMeta,
    ToolCallDelta, UpstreamHttpVersion, WebSocketPoolKind,
};
use gateway_core::lifecycle::CancellationToken;
use gateway_core::metering::{CalculatedCost, CostSource, ProviderReportedCost, Usage};
use gateway_core::operation::ClientTurn;
use gateway_core::operation::{GenerateRequest, Operation, ProtocolPayload, ProviderSessionState};
use gateway_core::policy::ClientApiKeyId;
use gateway_core::routing::{
    AccountRoutingSnapshot, ClientRoutingScope, ConfigRevision, FrozenAccountScope,
    ModelCapabilities, ProviderCatalogGeneration, ProviderKind, ProviderModel,
    ProviderModelCapabilities, PublicModelId, RoutingContext, RoutingPlan, RuntimeAccount,
    RuntimeAccountDirectory, RuntimeSnapshot, UpstreamModelId,
};
use gateway_core::settings::OverloadWaitAction;
use gateway_core::upstream::{UpstreamSendState, UpstreamTransport};
use serde_json::{Map, Value, json};

#[derive(Default)]
struct RetryMarkers {
    entries: Mutex<BTreeMap<String, ModelRequestId>>,
    unavailable: bool,
    stalled: bool,
}

fn retry_marker_key(key: &ClientRetryKey) -> String {
    format!(
        "{}/{}/{}",
        key.client_key_id.as_str(),
        key.turn.thread_id(),
        key.turn.turn_id()
    )
}

impl ClientRetryStore for RetryMarkers {
    fn load<'a>(
        &'a self,
        key: &'a ClientRetryKey,
    ) -> futures::future::BoxFuture<'a, Result<Option<ModelRequestId>, StoreError>> {
        Box::pin(async move {
            if self.stalled {
                return futures::future::pending().await;
            }
            if self.unavailable {
                return Err(StoreError::new(StoreErrorKind::Unavailable));
            }
            Ok(self
                .entries
                .lock()
                .unwrap()
                .get(&retry_marker_key(key))
                .cloned())
        })
    }

    fn record_failure<'a>(
        &'a self,
        key: &'a ClientRetryKey,
        version: &'a ModelRequestId,
        ttl: Duration,
    ) -> futures::future::BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            assert_eq!(ttl, Duration::from_secs(300));
            if self.stalled {
                return futures::future::pending().await;
            }
            if self.unavailable {
                return Err(StoreError::new(StoreErrorKind::Unavailable));
            }
            self.entries
                .lock()
                .unwrap()
                .insert(retry_marker_key(key), version.clone());
            Ok(())
        })
    }

    fn clear_failure<'a>(
        &'a self,
        key: &'a ClientRetryKey,
        expected: &'a ModelRequestId,
    ) -> futures::future::BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            if self.stalled {
                return futures::future::pending().await;
            }
            if self.unavailable {
                return Err(StoreError::new(StoreErrorKind::Unavailable));
            }
            let mut entries = self.entries.lock().unwrap();
            if entries.get(&retry_marker_key(key)) == Some(expected) {
                entries.remove(&retry_marker_key(key));
            }
            Ok(())
        })
    }
}

fn retry_turn_operation(thread: &str, turn: &str) -> Operation {
    let Operation::Generate(request) = generate_operation() else {
        unreachable!()
    };
    Operation::Generate(
        request.with_client_turn(ClientTurn::new(thread.to_owned(), turn.to_owned())),
    )
}

fn retry_failure() -> Script {
    Script::Stream {
        account_id: "acct_first",
        items: vec![Err(ProviderError::new(
            ProviderErrorKind::Unavailable,
            UpstreamSendState::Sent,
        )
        .with_status(503)
        .with_replay_safe()
        .with_transient_retry(
            Duration::ZERO,
            Duration::ZERO,
            Duration::ZERO,
            TransientRetryPolicy::RetryThenReturnError,
        ))],
    }
}

fn retry_coordinator(
    scripts: Vec<Script>,
    markers: Arc<RetryMarkers>,
) -> (AttemptCoordinator<FakeStore>, Arc<ScriptedProvider>) {
    let provider = Arc::new(ScriptedProvider::new(scripts));
    let mut registry = ProviderRegistry::builder();
    registry.register(provider.clone()).unwrap();
    let engine = GatewayEngine::new(Arc::new(FakeStore::default()), registry.build())
        .with_client_retry_store(markers);
    (AttemptCoordinator::new(engine), provider)
}

fn retry_session(
    coordinator: &AttemptCoordinator<FakeStore>,
    id: &str,
    operation: Operation,
    client: &str,
) -> gateway_core::engine::ResponseExecutionSession<FakeStore> {
    let mut request = model_request(&operation, SystemTime::now() + Duration::from_secs(30));
    request.id = ModelRequestId::new(id).unwrap();
    request.client_api_key_ref = ClientApiKeyId::new(client).unwrap();
    block_on(coordinator.start(
        request,
        operation.clone(),
        transient_retry_plan(&operation, 5),
        None,
        None,
        CancellationToken::new(),
    ))
    .unwrap()
}

#[test]
fn client_retry_should_skip_repeated_budget_and_clear_before_completed_delivery() {
    let markers = Arc::new(RetryMarkers::default());
    let mut scripts = (0..7).map(|_| retry_failure()).collect::<Vec<_>>();
    scripts.push(Script::HangingStream {
        account_id: "acct_first",
        items: complete_stream(None),
    });
    scripts.extend([
        retry_failure(),
        retry_failure(),
        Script::Stream {
            account_id: "acct_first",
            items: complete_stream(None),
        },
    ]);
    let (coordinator, provider) = retry_coordinator(scripts, markers.clone());
    let operation = retry_turn_operation("thread", "turn");
    for (id, expected) in [("req_initial", 6), ("req_retry", 7)] {
        let mut session = retry_session(&coordinator, id, operation.clone(), "key_client_1");
        assert!(block_on(session.collect_uncommitted()).is_err());
        assert_eq!(provider.contexts.lock().unwrap().len(), expected);
        let trace = session.trace().snapshot().unwrap();
        let decision = trace["events"]
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .find(|event| event["stage"] == "retry.decided")
            .unwrap();
        assert_eq!(decision["data"]["clientRetrySuppressed"], id == "req_retry");
        assert_eq!(decision["data"]["providerProvedReplaySafe"], true);
        assert_eq!(decision["data"]["retryProhibited"], false);
        assert_eq!(decision["data"]["replayBarrierReached"], false);
        assert_eq!(decision["data"]["retryable"], false);
    }
    let mut recovered = retry_session(
        &coordinator,
        "req_recovered",
        operation.clone(),
        "key_client_1",
    );
    block_on(recovered.next_event()).unwrap().unwrap();
    block_on(recovered.commit_downstream(Some(200))).unwrap();
    let completed = block_on(recovered.next_event()).unwrap().unwrap();
    assert!(completed.into_provider_events().iter().any(|event| {
        event
            .canonical_facts()
            .iter()
            .any(|fact| matches!(fact, GatewayEvent::Completed(_)))
    }));
    assert!(markers.entries.lock().unwrap().is_empty());
    assert!(!recovered.is_finalized());
    // 输入可以随工具结果改变，正常续请求沿用同轮次但重新获得网关预算
    let mut followup = retry_session(&coordinator, "req_followup", operation, "key_client_1");
    block_on(followup.collect_uncommitted()).unwrap();
    block_on(followup.commit_downstream(Some(200))).unwrap();
    assert_eq!(provider.contexts.lock().unwrap().len(), 11);
    block_on(recovered.cancel_and_finalize()).unwrap();
}

#[test]
fn client_retry_should_record_atomic_failure_before_delivering_its_events() {
    let markers = Arc::new(RetryMarkers::default());
    let (coordinator, provider) = retry_coordinator(
        vec![
            Script::Stream {
                account_id: "acct_first",
                items: vec![
                    Ok(GatewayEvent::Started(ResponseMeta::new("resp", "gpt-5"))),
                    Err(
                        atomic_response_failed("resp", "failed").with_transient_retry(
                            Duration::ZERO,
                            Duration::ZERO,
                            Duration::ZERO,
                            TransientRetryPolicy::RetryThenReturnError,
                        ),
                    ),
                ],
            },
            retry_failure(),
        ],
        markers.clone(),
    );
    let operation = retry_turn_operation("thread", "turn");
    let mut first = retry_session(
        &coordinator,
        "req_atomic",
        operation.clone(),
        "key_client_1",
    );
    block_on(first.next_event()).unwrap().unwrap();
    block_on(first.commit_downstream(Some(200))).unwrap();
    block_on(first.next_event()).unwrap().unwrap();
    assert_eq!(
        markers
            .entries
            .lock()
            .unwrap()
            .values()
            .next()
            .unwrap()
            .as_str(),
        "req_atomic"
    );
    // 不驱动旧请求 EOF，新请求此时已经必须看到失败标记
    let mut retry = retry_session(&coordinator, "req_atomic_retry", operation, "key_client_1");
    assert!(block_on(retry.collect_uncommitted()).is_err());
    assert_eq!(provider.contexts.lock().unwrap().len(), 2);
    block_on(first.cancel_and_finalize()).unwrap();
    assert_eq!(
        markers
            .entries
            .lock()
            .unwrap()
            .values()
            .next()
            .unwrap()
            .as_str(),
        "req_atomic_retry"
    );
}

#[test]
fn client_retry_late_success_should_keep_a_newer_failure() {
    let markers = Arc::new(RetryMarkers::default());
    markers.entries.lock().unwrap().insert(
        "key_client_1/thread/turn".to_owned(),
        ModelRequestId::new("req_old").unwrap(),
    );
    let (coordinator, _) = retry_coordinator(
        vec![
            Script::HangingStream {
                account_id: "acct_first",
                items: complete_stream(None),
            },
            retry_failure(),
        ],
        markers.clone(),
    );
    let operation = retry_turn_operation("thread", "turn");
    let mut slow = retry_session(&coordinator, "req_slow", operation.clone(), "key_client_1");
    block_on(slow.next_event()).unwrap().unwrap();
    block_on(slow.commit_downstream(Some(200))).unwrap();
    let mut newer = retry_session(&coordinator, "req_newer", operation, "key_client_1");
    assert!(block_on(newer.collect_uncommitted()).is_err());
    block_on(slow.next_event()).unwrap().unwrap();
    assert_eq!(
        markers
            .entries
            .lock()
            .unwrap()
            .values()
            .next()
            .unwrap()
            .as_str(),
        "req_newer"
    );
    block_on(slow.cancel_and_finalize()).unwrap();
}

#[test]
fn client_retry_should_isolate_client_thread_and_turn_and_ignore_missing_identity() {
    for (client, operation) in [
        ("key_other", retry_turn_operation("thread", "turn")),
        ("key_client_1", retry_turn_operation("other", "turn")),
        ("key_client_1", retry_turn_operation("thread", "other")),
        ("key_client_1", generate_operation()),
    ] {
        let markers = Arc::new(RetryMarkers::default());
        markers.entries.lock().unwrap().insert(
            "key_client_1/thread/turn".to_owned(),
            ModelRequestId::new("req_old").unwrap(),
        );
        let (coordinator, provider) = retry_coordinator(
            vec![
                retry_failure(),
                Script::Stream {
                    account_id: "acct_first",
                    items: complete_stream(None),
                },
            ],
            markers.clone(),
        );
        let mut session = retry_session(&coordinator, "req_distinct", operation, client);
        block_on(session.collect_uncommitted()).unwrap();
        block_on(session.commit_downstream(Some(200))).unwrap();
        assert_eq!(provider.contexts.lock().unwrap().len(), 2);
        assert_eq!(markers.entries.lock().unwrap().len(), 1);
    }
}

#[test]
fn client_retry_store_failure_or_timeout_should_preserve_original_retries_and_error() {
    for stalled in [false, true] {
        let markers = Arc::new(RetryMarkers {
            unavailable: !stalled,
            stalled,
            ..Default::default()
        });
        let (coordinator, provider) =
            retry_coordinator((0..6).map(|_| retry_failure()).collect(), markers);
        let started = std::time::Instant::now();
        let mut session = retry_session(
            &coordinator,
            "req_unavailable",
            retry_turn_operation("thread", "turn"),
            "key_client_1",
        );
        let Err(EngineError::Provider(error)) = block_on(session.collect_uncommitted()) else {
            panic!("original upstream failure");
        };
        assert_eq!(error.upstream_status(), Some(503));
        assert_eq!(provider.contexts.lock().unwrap().len(), 6);
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}

#[test]
fn client_retry_should_preserve_other_retry_policies_and_not_mark_their_failures() {
    for seeded in [false, true] {
        let markers = Arc::new(RetryMarkers::default());
        if seeded {
            markers.entries.lock().unwrap().insert(
                "key_client_1/thread/turn".to_owned(),
                ModelRequestId::new("req_old").unwrap(),
            );
        }
        let failure = || {
            ProviderError::new(ProviderErrorKind::RateLimited, UpstreamSendState::Sent)
                .with_status(429)
                .with_replay_safe()
                .with_transient_retry(
                    Duration::ZERO,
                    Duration::ZERO,
                    Duration::ZERO,
                    TransientRetryPolicy::RetryThenRotateAccount,
                )
        };
        let scripts = vec![
            Script::Stream {
                account_id: "acct_first",
                items: vec![Err(failure())],
            },
            // 已提交输出后的失败直接交回客户端，不应创建或刷新本策略标记
            Script::Stream {
                account_id: "acct_first",
                items: vec![
                    Ok(GatewayEvent::Started(ResponseMeta::new("resp", "gpt-5"))),
                    Err(failure()),
                ],
            },
        ];
        let (coordinator, provider) = retry_coordinator(scripts, markers.clone());
        let mut session = retry_session(
            &coordinator,
            "req_other_policy",
            retry_turn_operation("thread", "turn"),
            "key_client_1",
        );
        block_on(session.next_event()).unwrap().unwrap();
        block_on(session.commit_downstream(Some(200))).unwrap();
        assert!(block_on(session.next_event()).is_err());
        assert_eq!(provider.contexts.lock().unwrap().len(), 2);
        let entries = markers.entries.lock().unwrap();
        assert_eq!(entries.len(), usize::from(seeded));
        if seeded {
            assert_eq!(entries.values().next().unwrap().as_str(), "req_old");
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
struct FinalState {
    provider: Option<ProviderExecutionIdentity>,
    provider_account_ref: Option<ProviderAccountId>,
    upstream_model_id: Option<UpstreamModelId>,
    error_message: Option<String>,
    error_kind: Option<GatewayErrorKind>,
    diagnostic_trace_json: Option<String>,
    outcome: ExecutionOutcome,
    send_state: UpstreamSendState,
    attempt_count: u32,
    committed: bool,
    client_status_code: Option<u16>,
    total_tokens: Option<u64>,
    image_input_tokens: Option<u64>,
    image_output_tokens: Option<u64>,
    image_generation_succeeded: Option<bool>,
    provider_error_code: Option<String>,
    error_details: Option<String>,
    retry_after_ms: Option<u64>,
    latency_ms: Option<u64>,
    client_response_id: Option<String>,
    upstream_response_id: Option<String>,
    upstream_transport: Option<String>,
    http_version: Option<String>,
    websocket_pool: Option<String>,
    service_tier: Option<String>,
    upstream_request_id: Option<String>,
    upstream_status_code: Option<u16>,
    transport_decision_wait_ms: Option<u64>,
    connect_ms: Option<u64>,
    headers_ms: Option<u64>,
    first_event_ms: Option<u64>,
    first_reasoning_ms: Option<u64>,
    first_text_ms: Option<u64>,
    first_token_ms: Option<u64>,
    provider_processing_ms: Option<u64>,
    upstream_response_ms: Option<u64>,
    upstream_api_overhead_ms: Option<f64>,
    upstream_engine_ms: Option<f64>,
    upstream_model_ttft_ms: Option<f64>,
    upstream_model_generation_ms: Option<f64>,
    upstream_pre_visible_inference_ms: Option<f64>,
    provider_metadata_json: Option<String>,
    cost_source: CostSource,
    cost_ticks: Option<u128>,
}

#[derive(Default)]
struct StoreState {
    created: usize,
    attempts: Vec<AttemptRecord>,
    send_states: Vec<UpstreamSendState>,
    commits: usize,
    committed_statuses: Vec<Option<u16>>,
    recorded_statuses: Vec<u16>,
    intermediate_failures: usize,
    intermediate_status_codes: Vec<Option<u16>>,
    intermediate_request_ids: Vec<Option<String>>,
    finalizations: Vec<FinalState>,
}

#[derive(Default)]
struct FakeStore {
    state: Mutex<StoreState>,
    failures: BTreeSet<StoreWriteFailure>,
    create_gate: Mutex<Option<oneshot::Receiver<()>>>,
    finalize_gate: Mutex<Option<oneshot::Receiver<()>>>,
    send_gate: Mutex<Option<oneshot::Receiver<()>>>,
    intermediate_gate: Mutex<Option<oneshot::Receiver<()>>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum StoreWriteFailure {
    Create,
    Commit,
    Finalize,
}

impl FakeStore {
    fn failing(failure: StoreWriteFailure) -> Self {
        Self {
            failures: BTreeSet::from([failure]),
            ..Self::default()
        }
    }

    fn fails(&self, failure: StoreWriteFailure) -> Result<(), StoreError> {
        if self.failures.contains(&failure) {
            Err(StoreError::new(StoreErrorKind::Unavailable))
        } else {
            Ok(())
        }
    }
}

#[async_trait]
impl ExecutionStore for FakeStore {
    async fn create_model_request(&self, _request: NewModelRequest) -> Result<(), StoreError> {
        self.fails(StoreWriteFailure::Create)?;
        self.state.lock().expect("store lock").created += 1;
        let gate = self.create_gate.lock().expect("create gate lock").take();
        if let Some(gate) = gate {
            gate.await.expect("create released");
        }
        Ok(())
    }

    async fn record_attempt(&self, attempt: AttemptRecord) -> Result<(), StoreError> {
        self.state
            .lock()
            .expect("store lock")
            .attempts
            .push(attempt);
        Ok(())
    }

    async fn mark_send_state(
        &self,
        _request_id: &ModelRequestId,
        state: UpstreamSendState,
    ) -> Result<(), StoreError> {
        self.state
            .lock()
            .expect("store lock")
            .send_states
            .push(state);
        let gate = self.send_gate.lock().expect("send gate lock").take();
        if let Some(gate) = gate {
            gate.await.expect("send state write released");
        }
        Ok(())
    }

    async fn mark_downstream_committed(
        &self,
        _request_id: &ModelRequestId,
        _committed_at: SystemTime,
        client_status_code: Option<u16>,
    ) -> Result<(), StoreError> {
        self.fails(StoreWriteFailure::Commit)?;
        let mut state = self.state.lock().expect("store lock");
        state.commits += 1;
        state.committed_statuses.push(client_status_code);
        Ok(())
    }

    async fn record_client_status(
        &self,
        _request_id: &ModelRequestId,
        client_status_code: u16,
    ) -> Result<(), StoreError> {
        self.state
            .lock()
            .expect("store lock")
            .recorded_statuses
            .push(client_status_code);
        Ok(())
    }

    async fn record_intermediate_failure(
        &self,
        failure: IntermediateFailure,
    ) -> Result<(), StoreError> {
        {
            let mut state = self.state.lock().expect("store lock");
            state.intermediate_failures += 1;
            state
                .intermediate_status_codes
                .push(failure.upstream_status_code);
            state
                .intermediate_request_ids
                .push(failure.upstream_request_id);
        }
        let gate = self
            .intermediate_gate
            .lock()
            .expect("intermediate gate lock")
            .take();
        if let Some(gate) = gate {
            gate.await.expect("intermediate failure write released");
        }
        Ok(())
    }

    async fn finalize_model_request(
        &self,
        finalization: ModelRequestFinalization,
    ) -> Result<(), StoreError> {
        self.fails(StoreWriteFailure::Finalize)?;
        self.state
            .lock()
            .expect("store lock")
            .finalizations
            .push(FinalState {
                provider: finalization.provider,
                provider_account_ref: finalization.provider_account_ref,
                upstream_model_id: finalization.upstream_model_id,
                error_message: finalization
                    .error
                    .as_ref()
                    .map(|error| error.safe_message().to_owned()),
                error_kind: finalization.error.as_ref().map(|error| error.kind()),
                diagnostic_trace_json: finalization.diagnostic_trace_json,
                outcome: finalization.outcome,
                send_state: finalization.send_state,
                attempt_count: finalization.attempt_count,
                committed: finalization.downstream_committed_at.is_some(),
                client_status_code: finalization.client_status_code,
                total_tokens: finalization.usage.total_tokens,
                image_input_tokens: finalization.usage.image_input_tokens,
                image_output_tokens: finalization.usage.image_output_tokens,
                image_generation_succeeded: finalization.image_generation_succeeded,
                provider_error_code: finalization.provider_error_code,
                error_details: finalization.error_details,
                retry_after_ms: finalization.retry_after_ms,
                latency_ms: finalization.timings.latency_ms,
                client_response_id: finalization.client_response_id,
                upstream_response_id: finalization.upstream_response_id,
                upstream_transport: finalization.upstream_transport,
                http_version: finalization.http_version,
                websocket_pool: finalization.websocket_pool,
                service_tier: finalization.service_tier,
                upstream_request_id: finalization.upstream_request_id,
                upstream_status_code: finalization.upstream_status_code,
                transport_decision_wait_ms: finalization.timings.transport_decision_wait_ms,
                connect_ms: finalization.timings.connect_ms,
                headers_ms: finalization.timings.headers_ms,
                first_event_ms: finalization.timings.first_event_ms,
                first_reasoning_ms: finalization.timings.first_reasoning_ms,
                first_text_ms: finalization.timings.first_text_ms,
                first_token_ms: finalization.timings.first_token_ms,
                provider_processing_ms: finalization.timings.provider_processing_ms,
                upstream_response_ms: finalization.timings.upstream_response_ms,
                upstream_api_overhead_ms: finalization.timings.upstream_api_overhead_ms,
                upstream_engine_ms: finalization.timings.upstream_engine_ms,
                upstream_model_ttft_ms: finalization.timings.upstream_model_ttft_ms,
                upstream_model_generation_ms: finalization.timings.upstream_model_generation_ms,
                upstream_pre_visible_inference_ms: finalization
                    .timings
                    .upstream_pre_visible_inference_ms,
                provider_metadata_json: finalization.provider_metadata_json,
                cost_source: finalization.cost.source(),
                cost_ticks: finalization
                    .cost
                    .total()
                    .map(|total| total.amount().scaled()),
            });
        let gate = self
            .finalize_gate
            .lock()
            .expect("finalize gate lock")
            .take();
        if let Some(gate) = gate {
            gate.await.expect("finalize released");
        }
        Ok(())
    }

    async fn recover_expired(&self, _now: SystemTime) -> Result<RecoveryReport, StoreError> {
        Ok(RecoveryReport::default())
    }
}

enum Script {
    ProtectedStream {
        account_id: &'static str,
        items: Vec<Result<GatewayEvent, ProviderError>>,
    },
    Stream {
        account_id: &'static str,
        items: Vec<Result<GatewayEvent, ProviderError>>,
    },
    /// 产出 `items` 后永久悬挂的流；用于逼出会话级 deadline
    HangingStream {
        account_id: &'static str,
        items: Vec<Result<GatewayEvent, ProviderError>>,
    },
    ObservedStream {
        account_id: &'static str,
        items: Vec<Result<ProviderEvent, ProviderError>>,
    },
    WithoutAccount,
    Error(ProviderError),
    Pending,
}

struct ScriptedProvider {
    reasoning_efforts: Mutex<VecDeque<Option<String>>>,
    provider_name: &'static str,
    profile_generation: AtomicUsize,
    default_profile_calls: AtomicUsize,
    default_profile: Mutex<Option<gateway_core::account::OpaqueProviderData>>,
    default_profile_error: Mutex<Option<ProviderError>>,
    scripts: Mutex<VecDeque<Script>>,
    contexts: Mutex<Vec<AttemptContext>>,
    operations: Mutex<Vec<Operation>>,
    released_leases: Arc<AtomicUsize>,
}

struct TrackedLease(Arc<AtomicUsize>);

impl Drop for TrackedLease {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

impl ScriptedProvider {
    fn new(scripts: Vec<Script>) -> Self {
        Self::named("openai", scripts)
    }

    /// 双 Provider 计划需要第二个 Provider 实例扮演跨候选推进的目标。
    fn named(provider_name: &'static str, scripts: Vec<Script>) -> Self {
        Self {
            provider_name,
            reasoning_efforts: Mutex::default(),
            profile_generation: AtomicUsize::new(1),
            default_profile_calls: AtomicUsize::new(0),
            default_profile: Mutex::new(None),
            default_profile_error: Mutex::new(None),
            scripts: Mutex::new(scripts.into()),
            contexts: Mutex::new(Vec::new()),
            operations: Mutex::new(Vec::new()),
            released_leases: Arc::new(AtomicUsize::new(0)),
        }
    }
}

#[async_trait]
impl Provider for ScriptedProvider {
    fn resolve_request_profile(
        &self,
        configuration: &gateway_core::account::OpaqueProviderData,
    ) -> Result<gateway_core::account::OpaqueProviderData, ProviderError> {
        let mut fields = configuration.clone().into_inner();
        fields.insert(
            "generation".to_owned(),
            json!(self.profile_generation.load(Ordering::SeqCst)),
        );
        Ok(gateway_core::account::OpaqueProviderData::new(fields))
    }

    fn default_request_profile(
        &self,
    ) -> Result<Option<gateway_core::account::OpaqueProviderData>, ProviderError> {
        self.default_profile_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(error) = self.default_profile_error.lock().unwrap().take() {
            return Err(error);
        }
        Ok(self.default_profile.lock().unwrap().clone())
    }

    fn name(&self) -> &'static str {
        self.provider_name
    }

    fn catalog_generation(&self) -> ProviderCatalogGeneration {
        ProviderCatalogGeneration::default()
    }

    async fn query_model_capabilities(
        &self,
    ) -> Result<Vec<ProviderModelCapabilities>, ProviderError> {
        Ok(Vec::new())
    }

    async fn execute(
        self: Arc<Self>,
        request: ProviderRequest,
        context: AttemptContext,
    ) -> Result<ProviderStream, ProviderError> {
        self.operations
            .lock()
            .expect("operations lock")
            .push(request.operation().clone());
        self.contexts
            .lock()
            .expect("contexts lock")
            .push(context.clone());
        // 模拟官方发布在每次上游尝试开始后推进，重试应继续使用首次解析版本
        self.profile_generation.fetch_add(1, Ordering::SeqCst);
        let script = self
            .scripts
            .lock()
            .expect("scripts lock")
            .pop_front()
            .expect("one script per provider call");
        let protected = matches!(script, Script::ProtectedStream { .. });
        match script {
            Script::Error(error) => Err(error),
            Script::WithoutAccount => {
                let candidate = request.candidate();
                let metadata = ProviderCallMetadata::without_account(
                    candidate.provider().clone(),
                    candidate.upstream_model().cloned(),
                    UpstreamTransport::new("http").unwrap(),
                );
                Ok(ProviderStream::new(metadata, futures::stream::empty(), ()))
            }
            Script::Pending => futures::future::pending().await,
            Script::Stream { account_id, items }
            | Script::ProtectedStream { account_id, items } => {
                let candidate = request.candidate();
                let metadata = ProviderCallMetadata::new(
                    candidate.provider().clone(),
                    candidate
                        .upstream_model()
                        .cloned()
                        .expect("model route candidate"),
                    ProviderAccountId::new(account_id).expect("account id"),
                    UpstreamTransport::new("http_sse").expect("transport"),
                )
                .with_upstream_request_id(OpaqueUpstreamValue::new("upstream-request"));
                let metadata = metadata
                    .with_credential_revision(
                        gateway_core::account::CredentialRevision::new(7).unwrap(),
                    )
                    .with_default_reasoning_effort(
                        self.reasoning_efforts.lock().unwrap().pop_front().flatten(),
                    );
                let stream = ProviderStream::new(
                    metadata,
                    Box::pin(futures::stream::iter(
                        items.into_iter().map(canonical_provider_event),
                    )),
                    TrackedLease(Arc::clone(&self.released_leases)),
                );
                if protected {
                    context
                        .execute_middleware(
                            request.operation().clone(),
                            candidate.provider().clone(),
                            Some("gpt-5".into()),
                            ProviderAccountId::new(account_id).unwrap(),
                            Box::new(move |_, _| Box::pin(async move { Ok(stream) })),
                        )
                        .await
                } else {
                    Ok(stream)
                }
            }
            Script::HangingStream { account_id, items } => {
                let candidate = request.candidate();
                let metadata = ProviderCallMetadata::new(
                    candidate.provider().clone(),
                    candidate
                        .upstream_model()
                        .cloned()
                        .expect("model route candidate"),
                    ProviderAccountId::new(account_id).expect("account id"),
                    UpstreamTransport::new("http_sse").expect("transport"),
                );
                Ok(ProviderStream::new(
                    metadata,
                    Box::pin(
                        futures::stream::iter(items.into_iter().map(canonical_provider_event))
                            .chain(futures::stream::pending()),
                    ),
                    TrackedLease(Arc::clone(&self.released_leases)),
                ))
            }
            Script::ObservedStream { account_id, items } => {
                let candidate = request.candidate();
                let metadata = ProviderCallMetadata::new(
                    candidate.provider().clone(),
                    candidate
                        .upstream_model()
                        .cloned()
                        .expect("model route candidate"),
                    ProviderAccountId::new(account_id).expect("account id"),
                    UpstreamTransport::new("websocket").expect("planned transport"),
                );
                Ok(ProviderStream::new(
                    metadata,
                    Box::pin(futures::stream::iter(items)),
                    (),
                ))
            }
        }
    }
}

fn generate_operation() -> Operation {
    let body = json!({
        "model": "gpt-5",
        "input": [{"type": "message", "role": "user", "content": "hello"}],
    });
    Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object("openai", body.as_object().expect("request object").clone())
            .expect("OpenAI payload"),
    ))
}

fn image_generate_operation() -> Operation {
    let body = json!({
        "model": "gpt-5",
        "input": [{"type": "message", "role": "user", "content": "draw"}],
        "tools": [{"type": "image_generation"}],
    });
    Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object("openai", body.as_object().expect("request object").clone())
            .expect("OpenAI payload"),
    ))
}

fn complete_stream(total_tokens: Option<u64>) -> Vec<Result<GatewayEvent, ProviderError>> {
    let mut events = vec![Ok(GatewayEvent::Started(ResponseMeta::new(
        "response-1",
        "gpt-5",
    )))];
    if total_tokens.is_some() {
        events.push(Ok(GatewayEvent::Usage(Usage {
            total_tokens,
            ..Usage::new()
        })));
    }
    events.push(Ok(GatewayEvent::Completed(ResponseMeta::new(
        "response-1",
        "gpt-5",
    ))));
    events
}

fn canonical_provider_event(
    event: Result<GatewayEvent, ProviderError>,
) -> Result<ProviderEvent, ProviderError> {
    event.map(ProviderEvent::canonical)
}

fn atomic_response_failed(response_id: &str, marker: &str) -> ProviderError {
    let started = ProviderEvent::canonical_with_wire(
        vec![GatewayEvent::Started(ResponseMeta::new(
            response_id,
            "gpt-5",
        ))],
        ProtocolWireEvent::json(
            "openai",
            Some("response.created".to_owned()),
            json!({
                "type": "response.created",
                "response": {"id": response_id, "model": "gpt-5", "status": "in_progress"}
            }),
        )
        .expect("started wire"),
    );
    let failed = ProviderEvent::wire(
        ProtocolWireEvent::json(
            "openai",
            Some("response.failed".to_owned()),
            json!({
                "type": "response.failed",
                "response": {
                    "id": response_id,
                    "status": "failed",
                    "error": {"code": "rate_limit_exceeded", "message": marker}
                }
            }),
        )
        .expect("failed wire"),
    );
    ProviderError::new(ProviderErrorKind::RateLimited, UpstreamSendState::Sent)
        .with_status(429)
        .with_replay_safe()
        .with_atomic_client_events(vec![started, failed])
}

fn bare_atomic_response_failed(response_id: &str) -> ProviderError {
    let failed = ProviderEvent::canonical_with_wire(
        vec![GatewayEvent::Started(ResponseMeta::new(
            response_id,
            "fallback-model",
        ))],
        ProtocolWireEvent::json(
            "openai",
            Some("response.failed".to_owned()),
            json!({
                "type": "response.failed",
                "response": {
                    "id": response_id,
                    "status": "failed",
                    "error": {"code": "rate_limit_exceeded", "message": "bare failure"}
                }
            }),
        )
        .expect("bare failed wire"),
    );
    ProviderError::new(ProviderErrorKind::RateLimited, UpstreamSendState::Sent)
        .with_status(429)
        .with_replay_safe()
        .with_atomic_client_events(vec![failed])
}

fn atomic_history_unavailable(response_id: &str) -> ProviderError {
    let failed = ProviderEvent::wire(
        ProtocolWireEvent::json(
            "openai",
            Some("response.failed".to_owned()),
            json!({
                "type": "response.failed",
                "response": {
                    "id": response_id,
                    "status": "failed",
                    "error": {
                        "code": "previous_response_not_found",
                        "message": "Previous response was not found. Retrying the full request."
                    }
                }
            }),
        )
        .expect("history unavailable wire"),
    );
    ProviderError::new(
        ProviderErrorKind::ContinuationRecoveryRequired,
        UpstreamSendState::Sent,
    )
    .with_status(400)
    .with_continuation_failure(ContinuationFailure::HistoryUnavailable)
    .with_atomic_client_events(vec![failed])
}

fn image_stream(image_output_tokens: Option<u64>) -> Vec<Result<GatewayEvent, ProviderError>> {
    let mut usage = Usage::new();
    usage.input_tokens = Some(12);
    usage.output_tokens = Some(5);
    usage.image_input_tokens = Some(31);
    usage.image_output_tokens = image_output_tokens;
    usage.total_tokens = Some(17);
    vec![
        Ok(GatewayEvent::Started(ResponseMeta::new(
            "response-image",
            "gpt-5",
        ))),
        Ok(GatewayEvent::Usage(usage)),
        Ok(GatewayEvent::Completed(ResponseMeta::new(
            "response-image",
            "gpt-5",
        ))),
    ]
}

const ROTATION_TEST_ACCOUNTS: [&str; 33] = [
    "acct_rotation_0",
    "acct_rotation_1",
    "acct_rotation_2",
    "acct_rotation_3",
    "acct_rotation_4",
    "acct_rotation_5",
    "acct_rotation_6",
    "acct_rotation_7",
    "acct_rotation_8",
    "acct_rotation_9",
    "acct_rotation_10",
    "acct_rotation_11",
    "acct_rotation_12",
    "acct_rotation_13",
    "acct_rotation_14",
    "acct_rotation_15",
    "acct_rotation_16",
    "acct_rotation_17",
    "acct_rotation_18",
    "acct_rotation_19",
    "acct_rotation_20",
    "acct_rotation_21",
    "acct_rotation_22",
    "acct_rotation_23",
    "acct_rotation_24",
    "acct_rotation_25",
    "acct_rotation_26",
    "acct_rotation_27",
    "acct_rotation_28",
    "acct_rotation_29",
    "acct_rotation_30",
    "acct_rotation_31",
    "acct_rotation_32",
];

fn plan(operation: &Operation) -> RoutingPlan {
    plan_with_policy(
        operation,
        AccountSelectionPolicy::new(
            RotationStrategy::Smart,
            NonZeroU32::new(2).expect("account concurrency"),
        ),
    )
}

fn plan_with_policy(
    operation: &Operation,
    account_selection_policy: AccountSelectionPolicy,
) -> RoutingPlan {
    plan_with_location(operation, account_selection_policy, Default::default())
}

fn plan_with_location(
    operation: &Operation,
    account_selection_policy: AccountSelectionPolicy,
    request_location: gateway_core::account::RequestLocation,
) -> RoutingPlan {
    plan_with_profiles(
        operation,
        account_selection_policy,
        request_location,
        FastMode::Default,
        Default::default(),
    )
}

fn plan_with_profiles(
    operation: &Operation,
    account_selection_policy: AccountSelectionPolicy,
    request_location: gateway_core::account::RequestLocation,
    fast_mode: FastMode,
    profiles: BTreeMap<ProviderKind, gateway_core::account::OpaqueProviderData>,
) -> RoutingPlan {
    plan_with_settings(
        operation,
        account_selection_policy,
        request_location,
        fast_mode,
        profiles,
        |settings| settings,
    )
}

fn plan_with_settings(
    operation: &Operation,
    account_selection_policy: AccountSelectionPolicy,
    request_location: gateway_core::account::RequestLocation,
    fast_mode: FastMode,
    profiles: BTreeMap<ProviderKind, gateway_core::account::OpaqueProviderData>,
    configure: impl FnOnce(
        gateway_core::settings::SettingsValues,
    ) -> gateway_core::settings::SettingsValues,
) -> RoutingPlan {
    let provider = ProviderKind::new("openai").expect("provider");
    let public_model = PublicModelId::new("gpt-5").expect("public model");
    let capabilities = ModelCapabilities::new(BTreeSet::from([operation.kind()]), Some(32_000))
        .with_upstream_feature_validation();
    let directory = Arc::new(RuntimeAccountDirectory::new(
        [
            "acct_failed",
            "acct_first",
            "acct_image",
            "acct_observation_mismatch",
            "acct_observed",
            "acct_one",
            "acct_only",
            "acct_other",
            "acct_required",
            "acct_second",
            "acct_tool",
            "acct_two",
            "acct_wrong",
        ]
        .into_iter()
        .chain(ROTATION_TEST_ACCOUNTS)
        .map(|id| {
            (
                ProviderAccountId::new(id).expect("account"),
                RuntimeAccount::new(provider.clone(), BTreeSet::new()),
            )
        })
        .collect(),
    ));
    let snapshot = RuntimeSnapshot::new(
        ConfigRevision::new(1).expect("config revision"),
        configure(
            gateway_core::settings::SettingsValues::new(
                account_selection_policy.max_concurrent_per_account().get(),
                account_selection_policy.strategy().as_str(),
                Default::default(),
                None,
                None,
            )
            .with_smart_scheduling(account_selection_policy.smart_scheduling())
            .with_quota_reset_window_weights(account_selection_policy.quota_reset_window_weights())
            .with_max_account_rotations(account_selection_policy.max_account_rotations())
            .with_account_affinity(account_selection_policy.account_affinity())
            .with_session_affinity_ttl_hours(
                u32::try_from(account_selection_policy.session_affinity_ttl().as_secs() / 3600)
                    .unwrap(),
            )
            .with_request_location(request_location, true),
        ),
        vec![provider.clone()],
        vec![ProviderModel::new(
            provider.clone(),
            UpstreamModelId::new("gpt-5").expect("upstream model"),
            capabilities,
        )],
        Vec::new(),
    )
    .expect("snapshot")
    .with_account_directory(Arc::clone(&directory));
    snapshot
        .plan(
            &public_model,
            operation,
            Arc::new(
                FrozenAccountScope::new(directory, ClientRoutingScope::all_accounts())
                    .with_fast_mode_override(Some(fast_mode))
                    .with_request_profiles(profiles),
            ),
            &RoutingContext {
                required_provider: Some(provider),
                ..RoutingContext::default()
            },
        )
        .expect("routing plan")
}

/// 双 Provider 路由计划：候选顺序为 openai、xai，不锁定 required_provider，
/// 用于验证跨 Provider 候选推进受换号预算约束。
fn dual_provider_plan(operation: &Operation) -> RoutingPlan {
    let openai = ProviderKind::new("openai").expect("provider");
    let xai = ProviderKind::new("xai").expect("provider");
    let public_model = PublicModelId::new("gpt-5").expect("public model");
    let capabilities = ModelCapabilities::new(BTreeSet::from([operation.kind()]), Some(32_000))
        .with_upstream_feature_validation();
    let entries = [
        (openai.clone(), "acct_openai_first"),
        (openai.clone(), "acct_openai_second"),
        (openai.clone(), "acct_openai_third"),
        (openai.clone(), "acct_openai_fourth"),
        (xai.clone(), "acct_xai_first"),
    ]
    .into_iter()
    .map(|(provider, id)| {
        (
            ProviderAccountId::new(id).expect("account"),
            RuntimeAccount::new(provider, BTreeSet::new()),
        )
    })
    .collect();
    let directory = Arc::new(RuntimeAccountDirectory::new(entries));
    let snapshot = RuntimeSnapshot::new(
        ConfigRevision::new(1).expect("config revision"),
        gateway_core::settings::SettingsValues::new(2, "smart", Default::default(), None, None),
        vec![openai.clone(), xai.clone()],
        vec![
            ProviderModel::new(
                openai,
                UpstreamModelId::new("gpt-5").expect("upstream model"),
                capabilities.clone(),
            ),
            ProviderModel::new(
                xai,
                UpstreamModelId::new("gpt-5").expect("upstream model"),
                capabilities,
            ),
        ],
        Vec::new(),
    )
    .expect("snapshot")
    .with_account_directory(Arc::clone(&directory));
    snapshot
        .plan(
            &public_model,
            operation,
            Arc::new(FrozenAccountScope::new(
                directory,
                ClientRoutingScope::all_accounts(),
            )),
            &RoutingContext::default(),
        )
        .expect("routing plan")
}

fn builtin_identity(kind: &str, operation: &str) -> ProviderExecutionIdentity {
    ProviderExecutionIdentity {
        kind: ProviderKind::new(kind).unwrap(),
        origin: ProviderOrigin::Builtin,
        operation: Some(operation.to_owned()),
    }
}

fn model_request(operation: &Operation, deadline: SystemTime) -> NewModelRequest {
    let client_key = ClientApiKeyId::new("key_client_1").expect("client key id");
    NewModelRequest {
        admission_decision_ms: None,
        id: ModelRequestId::new("req_core_1").expect("request id"),
        client_api_key_name_snapshot: None,
        client_api_key_ref: client_key,
        config_revision: ConfigRevision::new(1).expect("config revision"),
        routing: AccountRoutingSnapshot::all(),
        protocol: "openai".to_owned(),
        operation: operation.kind(),
        endpoint: "responses".to_owned(),
        client_transport: "http_sse".to_owned(),
        requested_model: Some(PublicModelId::new("gpt-5").expect("model")),
        client_ip: Some("127.0.0.1".parse().expect("client IP")),
        user_agent: Some("gateway-core-test".to_owned()),
        reasoning_effort: Some("medium".to_owned()),
        reasoning_preset: Some("balanced".to_owned()),
        request_kind: Some("responses".to_owned()),
        subagent_kind: None,
        compact: false,
        continuation: Default::default(),
        image_generation_requested: operation.image_generation_requested(),
        started_at: SystemTime::now(),
        deadline_at: deadline.into(),
    }
}

fn coordinator(
    scripts: Vec<Script>,
) -> (
    AttemptCoordinator<FakeStore>,
    Arc<FakeStore>,
    Arc<ScriptedProvider>,
) {
    let store = Arc::new(FakeStore::default());
    coordinator_with_store(scripts, store)
}

fn coordinator_with_store(
    scripts: Vec<Script>,
    store: Arc<FakeStore>,
) -> (
    AttemptCoordinator<FakeStore>,
    Arc<FakeStore>,
    Arc<ScriptedProvider>,
) {
    let provider = Arc::new(ScriptedProvider::new(scripts));
    let mut registry = ProviderRegistry::builder();
    registry
        .register(provider.clone())
        .expect("register provider");
    let engine = GatewayEngine::new(store.clone(), registry.build());
    (AttemptCoordinator::new(engine), store, provider)
}

fn terminal_non_idempotent_failure(
    items: Vec<Result<GatewayEvent, ProviderError>>,
    continuation: Option<ContinuationBinding>,
) -> (Arc<FakeStore>, Arc<ScriptedProvider>) {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let (coordinator, store, provider) = coordinator(vec![
        Script::Stream {
            account_id: "acct_first",
            items,
        },
        Script::Stream {
            account_id: "acct_second",
            items: complete_stream(None),
        },
    ]);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        continuation,
        CancellationToken::new(),
    ))
    .expect("start execution");
    let error = block_on(session.collect_uncommitted()).expect_err("failure must be terminal");
    assert!(matches!(
        error,
        gateway_core::engine::EngineError::Provider(_)
    ));
    (store, provider)
}

#[test]
fn attempt_reasoning_effort_preserves_explicit_values_and_replaces_catalog_defaults() {
    for explicit in [None, Some("high")] {
        let operation = generate_operation();
        let route_plan = plan(&operation);
        let (coordinator, store, provider) = coordinator(vec![
            Script::Stream {
                account_id: "acct_one",
                items: vec![Err(ProviderError::new(
                    ProviderErrorKind::Unauthorized,
                    UpstreamSendState::Sent,
                )
                .with_replay_safe())],
            },
            Script::Stream {
                account_id: "acct_two",
                items: complete_stream(Some(12)),
            },
        ]);
        *provider.reasoning_efforts.lock().unwrap() = VecDeque::from([Some("low".into()), None]);
        let mut request = model_request(&operation, SystemTime::now() + Duration::from_secs(30));
        request.reasoning_effort = explicit.map(str::to_owned);
        let mut session = block_on(coordinator.start(
            request,
            operation,
            route_plan,
            None,
            None,
            CancellationToken::new(),
        ))
        .unwrap();
        block_on(session.collect_uncommitted()).unwrap();
        block_on(session.commit_downstream(Some(200))).unwrap();
        let state = store.state.lock().unwrap();
        assert_eq!(state.attempts.len(), 2);
        assert_eq!(
            state.attempts[0].reasoning_effort.as_deref(),
            explicit.or(Some("low"))
        );
        assert_eq!(state.attempts[1].reasoning_effort.as_deref(), explicit);
    }
}

#[test]
fn request_without_total_deadline_can_complete_after_ten_minutes() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let (coordinator, store, provider) = coordinator(vec![Script::Stream {
        account_id: "acct_one",
        items: complete_stream(Some(12)),
    }]);
    let mut request = model_request(&operation, SystemTime::now());
    request.started_at = SystemTime::now() - Duration::from_secs(601);
    request.deadline_at = gateway_core::lifecycle::Deadline::default();
    let mut session = block_on(coordinator.start(
        request,
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .expect("start long request");
    block_on(session.collect_uncommitted()).expect("collect long response");
    block_on(session.commit_downstream(Some(200))).expect("commit long response");
    assert!(session.is_finalized());
    assert_eq!(provider.contexts.lock().unwrap()[0].deadline().at(), None);
    let state = store.state.lock().unwrap();
    assert_eq!(state.finalizations[0].outcome, ExecutionOutcome::Succeeded);
    assert_eq!(state.attempts.len(), 1);
}

#[test]
fn success_updates_one_model_request_and_persists_usage() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let (coordinator, store, _) = coordinator(vec![Script::Stream {
        account_id: "acct_one",
        items: complete_stream(Some(12)),
    }]);

    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .expect("start execution");
    let events = block_on(session.collect_uncommitted()).expect("collect response");
    assert_eq!(events.len(), 3);
    let started_id = match &events[0].canonical_facts()[0] {
        GatewayEvent::Started(metadata) => metadata.response_id(),
        event => panic!("unexpected first event: {event:?}"),
    };
    let completed_id = match &events[2].canonical_facts()[0] {
        GatewayEvent::Completed(metadata) => metadata.response_id(),
        event => panic!("unexpected final event: {event:?}"),
    };
    assert_eq!(started_id, "response-1");
    assert_eq!(started_id, completed_id);
    assert!(!session.is_finalized());
    block_on(session.commit_downstream(Some(200))).expect("commit response");

    assert!(session.is_finalized());
    let state = store.state.lock().expect("store lock");
    assert_eq!(state.created, 1);
    assert_eq!(state.attempts.len(), 1);
    assert_eq!(state.commits, 1);
    assert_eq!(state.committed_statuses, vec![Some(200)]);
    assert_eq!(state.intermediate_failures, 0);
    let finalization = &state.finalizations[0];
    assert_eq!(state.attempts[0].provider_origin, ProviderOrigin::Builtin);
    assert_eq!(
        state.attempts[0].provider_operation.as_deref(),
        Some("generate")
    );
    assert_eq!(
        finalization.provider,
        Some(builtin_identity("openai", "generate"))
    );
    assert_eq!(finalization.outcome, ExecutionOutcome::Succeeded);
    assert_eq!(finalization.send_state, UpstreamSendState::Sent);
    assert_eq!(finalization.attempt_count, 1);
    assert!(finalization.committed);
    assert_eq!(finalization.client_status_code, Some(200));
    assert_eq!(finalization.total_tokens, Some(12));
    let trace: Value =
        serde_json::from_str(finalization.diagnostic_trace_json.as_deref().unwrap()).unwrap();
    let evidence = trace["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|event| event["stage"] == "request.usage")
        .unwrap();
    assert_eq!(evidence["data"]["totalTokens"], 12);
    assert_eq!(evidence["data"]["downstreamCommitted"], true);
    assert!(finalization.latency_ms.is_some());
    assert_eq!(finalization.client_response_id.as_deref(), Some(started_id));
    assert_eq!(
        finalization.upstream_response_id.as_deref(),
        Some("response-1")
    );
}

#[test]
fn observation_store_failures_never_block_successful_delivery() {
    for failure in [
        StoreWriteFailure::Create,
        StoreWriteFailure::Commit,
        StoreWriteFailure::Finalize,
    ] {
        let operation = generate_operation();
        let route_plan = plan(&operation);
        let store = Arc::new(FakeStore::failing(failure));
        let (coordinator, _, provider) = coordinator_with_store(
            vec![Script::Stream {
                account_id: "acct_one",
                items: complete_stream(None),
            }],
            store,
        );
        let mut session = block_on(coordinator.start(
            model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
            operation,
            route_plan,
            None,
            None,
            CancellationToken::new(),
        ))
        .expect("start execution");

        let events = block_on(session.collect_uncommitted())
            .unwrap_or_else(|error| panic!("{failure:?} blocked collection: {error}"));
        assert_eq!(events.len(), 2);
        block_on(session.commit_downstream(Some(200)))
            .unwrap_or_else(|error| panic!("{failure:?} blocked commit: {error}"));
        assert!(session.is_finalized());
        assert_eq!(provider.contexts.lock().expect("contexts lock").len(), 1);
    }
}

#[test]
fn native_endpoint_records_the_operation_instead_of_the_client_path() {
    use gateway_core::operation::{ProviderHttpMethod, ProviderHttpRequest, RawHttpPayload};

    let operation = Operation::ProviderHttp(
        ProviderHttpRequest::new(
            "models",
            ProviderHttpMethod::Get,
            None,
            Vec::new(),
            RawHttpPayload::new("provider-http", Bytes::new()).unwrap(),
        )
        .unwrap(),
    );
    let (coordinator, store, _) = coordinator(vec![Script::Stream {
        account_id: "acct_one",
        items: complete_stream(None),
    }]);
    let mut request = model_request(&operation, SystemTime::now() + Duration::from_secs(30));
    request.endpoint = "/v1/providers/openai/http/models".to_owned();
    request.protocol = "provider-http".to_owned();
    let route = plan(&operation);
    let mut session = block_on(coordinator.start(
        request,
        operation,
        route,
        None,
        None,
        CancellationToken::new(),
    ))
    .unwrap();
    block_on(session.collect_uncommitted()).unwrap();
    block_on(session.commit_downstream(Some(200))).unwrap();
    let state = store.state.lock().unwrap();
    assert_eq!(
        state.attempts[0].provider_operation.as_deref(),
        Some("models")
    );
    assert_eq!(
        state.finalizations[0].provider,
        Some(builtin_identity("openai", "models"))
    );
}

#[test]
fn terminal_provider_error_preserves_request_local_upstream_response() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let raw_body = Bytes::from_static(b"{\"upstream\":\"unchanged\"}\x00");
    let provider_error =
        ProviderError::new(ProviderErrorKind::InvalidRequest, UpstreamSendState::Sent)
            .with_client_visible_upstream_response(ClientVisibleUpstreamResponse::new(
                422,
                Some(b"application/problem+json".to_vec()),
                raw_body.clone(),
            ));
    let (coordinator, _, _) = coordinator(vec![Script::Error(provider_error)]);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .expect("start execution");

    let error = block_on(session.collect_uncommitted()).expect_err("provider rejection");
    let EngineError::Provider(error) = error else {
        panic!("expected provider error");
    };
    let response = error
        .client_visible_upstream_response()
        .expect("request-local upstream response");

    assert_eq!(response.status(), 422);
    assert_eq!(response.body(), &raw_body);
}

#[test]
fn success_preserves_opaque_upstream_response_id_and_builds_native_pin() {
    let response_id = format!("resp_{}\0opaque", "x".repeat(4_096));
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let (coordinator, store, _) = coordinator(vec![Script::Stream {
        account_id: "acct_one",
        items: vec![
            Ok(GatewayEvent::Started(ResponseMeta::new(
                response_id.clone(),
                "gpt-5",
            ))),
            Ok(GatewayEvent::Completed(ResponseMeta::new(
                response_id.clone(),
                "gpt-5",
            ))),
        ],
    }]);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .expect("start execution");

    block_on(session.collect_uncommitted()).expect("collect opaque response");
    let provider_state = ProviderSessionState::new("openai", Map::new()).expect("provider state");
    let pin = session
        .native_continuation_pin(&provider_state)
        .expect("native continuation pin");
    assert_eq!(pin.previous_response_id().as_str(), response_id);
    assert_eq!(pin.upstream_response_id().as_str(), response_id);

    block_on(session.commit_downstream(Some(200))).expect("commit response");
    let state = store.state.lock().expect("store lock");
    assert_eq!(
        state.finalizations[0].client_response_id,
        Some(response_id.clone())
    );
    assert_eq!(
        state.finalizations[0].upstream_response_id,
        Some(response_id)
    );
}

#[test]
fn canonical_identity_change_and_empty_terminal_id_are_observational() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let (coordinator, store, _) = coordinator(vec![Script::Stream {
        account_id: "acct_one",
        items: vec![
            Ok(GatewayEvent::Started(ResponseMeta::new(
                "response-created",
                "gpt-5",
            ))),
            Ok(GatewayEvent::Completed(ResponseMeta::new("", "gpt-5"))),
        ],
    }]);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .expect("start execution");

    block_on(session.collect_uncommitted()).expect("identity observation cannot fail delivery");
    let provider_state = ProviderSessionState::new("openai", Map::new()).expect("provider state");
    let pin = session
        .native_continuation_pin(&provider_state)
        .expect("empty opaque response ID remains recordable");
    assert_eq!(pin.previous_response_id().as_str(), "");
    assert_eq!(pin.upstream_response_id().as_str(), "");

    block_on(session.commit_downstream(Some(200))).expect("commit response");
    let state = store.state.lock().expect("store lock");
    assert_eq!(
        state.finalizations[0].client_response_id.as_deref(),
        Some("")
    );
    assert_eq!(
        state.finalizations[0].upstream_response_id.as_deref(),
        Some("")
    );
}

fn finalized_image_request(image_output_tokens: Option<u64>) -> FinalState {
    let operation = image_generate_operation();
    let route_plan = plan(&operation);
    let (coordinator, store, _) = coordinator(vec![Script::Stream {
        account_id: "acct_image",
        items: image_stream(image_output_tokens),
    }]);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .expect("start image execution");
    block_on(session.collect_uncommitted()).expect("collect image response");
    block_on(session.commit_downstream(Some(200))).expect("commit image response");

    store.state.lock().expect("store lock").finalizations[0].clone()
}

#[test]
fn image_request_with_output_should_persist_success_and_image_tokens() {
    let finalization = finalized_image_request(Some(9));

    assert_eq!(
        (
            finalization.image_generation_succeeded,
            finalization.image_input_tokens,
            finalization.image_output_tokens,
        ),
        (Some(true), Some(31), Some(9))
    );
}

#[test]
fn image_request_without_output_should_persist_failure() {
    let finalization = finalized_image_request(None);

    assert_eq!(finalization.image_generation_succeeded, Some(false));
}

#[test]
fn failed_image_request_should_persist_failure() {
    let operation = image_generate_operation();
    let route_plan = plan(&operation);
    let (coordinator, store, _) = coordinator(vec![Script::Stream {
        account_id: "acct_image",
        items: vec![Err(ProviderError::new(
            ProviderErrorKind::Protocol,
            UpstreamSendState::Sent,
        ))],
    }]);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .expect("start image execution");
    block_on(session.collect_uncommitted()).expect_err("image request should fail");
    let state = store.state.lock().expect("store lock");

    assert_eq!(
        state.finalizations[0].image_generation_succeeded,
        Some(false)
    );
}

#[test]
fn failure_request_id_prefers_error_then_response_observation() {
    for error_request_id in [None, Some("upstream-error")] {
        let operation = generate_operation();
        let route_plan = plan(&operation);
        let observation = ProviderResponseObservation::new(
            UpstreamTransport::new("http_sse").expect("transport"),
        )
        .with_status_code(200)
        .with_request_id(OpaqueUpstreamValue::new("upstream-opening"));
        let mut error =
            ProviderError::new(ProviderErrorKind::InvalidRequest, UpstreamSendState::Sent)
                .with_status(400);
        if let Some(request_id) = error_request_id {
            error = error.with_upstream_request_id(OpaqueUpstreamValue::new(request_id));
        }
        let (coordinator, store, _) = coordinator(vec![Script::ObservedStream {
            account_id: "acct_observed",
            items: vec![Ok(ProviderEvent::observation(observation)), Err(error)],
        }]);
        let mut session = block_on(coordinator.start(
            model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
            operation,
            route_plan,
            None,
            None,
            CancellationToken::new(),
        ))
        .expect("start execution");

        assert!(matches!(
            block_on(session.collect_uncommitted()),
            Err(EngineError::Provider(error)) if error.kind() == ProviderErrorKind::InvalidRequest
        ));
        let state = store.state.lock().expect("store lock");
        let finalization = &state.finalizations[0];
        assert_eq!(
            finalization.upstream_request_id.as_deref(),
            Some(error_request_id.unwrap_or("upstream-opening"))
        );
        assert_eq!(finalization.upstream_status_code, Some(400));
        let trace: Value =
            serde_json::from_str(finalization.diagnostic_trace_json.as_deref().unwrap()).unwrap();
        assert!(
            trace["events"]
                .as_array()
                .unwrap()
                .iter()
                .any(|event| event["stage"] == "request.usage"
                    && event["data"]["boundary"] == "finalization_prepared")
        );
    }
}

#[test]
fn response_observation_is_persisted_but_never_delivered() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let observation = ProviderResponseObservation::new(
        UpstreamTransport::new("http_sse").expect("actual transport"),
    )
    .with_http_version(UpstreamHttpVersion::Http2)
    .with_websocket_pool(WebSocketPoolKind::New)
    .with_status_code(200)
    .with_request_id(OpaqueUpstreamValue::new("upstream-observed"))
    .try_with_service_tier("priority")
    .expect("service tier")
    .with_timings(ProviderResponseTimings {
        transport_decision_wait_ms: Some(7),
        connect_ms: Some(11),
        headers_ms: Some(13),
        first_event_ms: Some(17),
        ..ProviderResponseTimings::default()
    });
    let mut items = vec![Ok(ProviderEvent::observation(observation))];
    items.extend(
        complete_stream(Some(21))
            .into_iter()
            .map(canonical_provider_event),
    );
    let (coordinator, store, _) = coordinator(vec![Script::ObservedStream {
        account_id: "acct_observed",
        items,
    }]);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .expect("start execution");

    let events = block_on(session.collect_uncommitted()).expect("collect response");
    assert_eq!(events.len(), 3);
    block_on(session.commit_downstream(Some(200))).expect("commit response");

    let state = store.state.lock().expect("store lock");
    let finalization = &state.finalizations[0];
    assert_eq!(finalization.upstream_transport.as_deref(), Some("http_sse"));
    assert_eq!(finalization.http_version.as_deref(), Some("HTTP/2"));
    assert_eq!(finalization.websocket_pool.as_deref(), Some("new"));
    assert_eq!(finalization.service_tier.as_deref(), Some("priority"));
    assert_eq!(
        finalization.upstream_request_id.as_deref(),
        Some("upstream-observed")
    );
    assert_eq!(finalization.upstream_status_code, Some(200));
    assert_eq!(finalization.transport_decision_wait_ms, Some(7));
    assert_eq!(finalization.connect_ms, Some(11));
    assert_eq!(finalization.headers_ms, Some(13));
    assert_eq!(finalization.first_event_ms, Some(17));
}

#[test]
fn mismatched_response_observation_should_not_interrupt_client_events() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let first = ProviderEvent::observation(ProviderResponseObservation::new(
        UpstreamTransport::new("websocket").expect("first transport"),
    ));
    let mismatched = ProviderEvent::observation(ProviderResponseObservation::new(
        UpstreamTransport::new("http_sse").expect("mismatched transport"),
    ));
    let mut items = vec![Ok(first), Ok(mismatched)];
    items.extend(
        complete_stream(None)
            .into_iter()
            .map(canonical_provider_event),
    );
    let (coordinator, store, _) = coordinator(vec![Script::ObservedStream {
        account_id: "acct_observation_mismatch",
        items,
    }]);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .expect("start execution");

    let events = block_on(session.collect_uncommitted()).expect("client events survive");
    block_on(session.commit_downstream(Some(200))).expect("commit response");

    assert_eq!(events.len(), 2);
    assert_eq!(
        store.state.lock().expect("store lock").finalizations[0]
            .upstream_transport
            .as_deref(),
        Some("websocket")
    );
}

#[test]
fn response_observation_should_persist_provider_metadata_and_output_timings() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let metadata = gateway_core::event::ProviderResponseMetadata::new(
        serde_json::json!({"effectiveModel": "gpt-test", "firstTokenMs": 23}).to_string(),
    )
    .expect("provider metadata object");
    let observation = ProviderResponseObservation::new(
        UpstreamTransport::new("websocket").expect("actual transport"),
    )
    .with_timings(ProviderResponseTimings {
        first_event_ms: Some(11),
        first_reasoning_ms: Some(17),
        first_text_ms: Some(19),
        first_token_ms: Some(17),
        provider_processing_ms: Some(5),
        ..ProviderResponseTimings::default()
    })
    .with_provider_metadata(metadata);
    let mut items = vec![Ok(ProviderEvent::observation(observation))];
    items.extend(
        complete_stream(Some(21))
            .into_iter()
            .map(canonical_provider_event),
    );
    let (coordinator, store, _) = coordinator(vec![Script::ObservedStream {
        account_id: "acct_observed",
        items,
    }]);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .expect("start execution");

    block_on(session.collect_uncommitted()).expect("collect response");
    block_on(session.commit_downstream(Some(200))).expect("commit response");

    let state = store.state.lock().expect("store lock");
    let finalization = &state.finalizations[0];
    assert_eq!(finalization.first_event_ms, Some(11));
    assert_eq!(finalization.first_reasoning_ms, Some(17));
    assert_eq!(finalization.first_text_ms, Some(19));
    assert_eq!(finalization.first_token_ms, Some(17));
    assert_eq!(finalization.provider_processing_ms, Some(5));
    assert_eq!(
        finalization.provider_metadata_json.as_deref(),
        Some("{\"effectiveModel\":\"gpt-test\",\"firstTokenMs\":23}")
    );
}

#[test]
fn empty_tool_call_delta_should_not_preempt_provider_first_token_timing() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let transport = UpstreamTransport::new("websocket").expect("actual transport");
    let initial_observation = ProviderResponseObservation::new(transport.clone());
    let output_observation =
        ProviderResponseObservation::new(transport).with_timings(ProviderResponseTimings {
            first_token_ms: Some(37),
            ..ProviderResponseTimings::default()
        });
    let items = vec![
        Ok(ProviderEvent::observation(initial_observation)),
        Ok(ProviderEvent::canonical(GatewayEvent::Started(
            ResponseMeta::new("response-tool", "gpt-5"),
        ))),
        Ok(ProviderEvent::canonical(GatewayEvent::ContentAdded(
            ContentItem::new(0, ContentKind::ToolCall),
        ))),
        Ok(ProviderEvent::canonical(GatewayEvent::ToolCallDelta(
            ToolCallDelta {
                content_index: 0,
                call_id: "call-tool".to_owned(),
                name: Some("apply_patch".to_owned()),
                arguments_delta: String::new(),
            },
        ))),
        Ok(ProviderEvent::observation(output_observation)),
        Ok(ProviderEvent::canonical(GatewayEvent::Completed(
            ResponseMeta::new("response-tool", "gpt-5"),
        ))),
    ];
    let (coordinator, store, _) = coordinator(vec![Script::ObservedStream {
        account_id: "acct_tool",
        items,
    }]);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .expect("start execution");

    block_on(session.collect_uncommitted()).expect("collect response");
    block_on(session.commit_downstream(Some(200))).expect("commit response");

    let state = store.state.lock().expect("store lock");
    assert_eq!(state.finalizations[0].first_token_ms, Some(37));
}

#[test]
fn canonical_output_does_not_invent_missing_provider_timings() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let mut items = complete_stream(None);
    items.splice(
        1..1,
        [
            Ok(GatewayEvent::ContentAdded(ContentItem::new(
                0,
                ContentKind::Text,
            ))),
            Ok(GatewayEvent::TextDelta(gateway_core::event::TextDelta {
                content_index: 0,
                text: "real content".to_owned(),
            })),
            Ok(GatewayEvent::ContentAdded(ContentItem::new(
                1,
                ContentKind::Reasoning,
            ))),
            Ok(GatewayEvent::ReasoningDelta(
                gateway_core::event::ReasoningDelta {
                    content_index: 1,
                    text: "real content".to_owned(),
                },
            )),
        ],
    );
    let (coordinator, store, _) = coordinator(vec![Script::Stream {
        account_id: "acct_observed",
        items,
    }]);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .unwrap();
    block_on(session.collect_uncommitted()).unwrap();
    block_on(session.commit_downstream(Some(200))).unwrap();

    let state = store.state.lock().unwrap();
    let timings = &state.finalizations[0];
    assert_eq!(timings.first_event_ms, None);
    assert_eq!(
        (
            timings.first_token_ms,
            timings.first_text_ms,
            timings.first_reasoning_ms
        ),
        (None, None, None)
    );
}

#[test]
fn unknown_wire_event_before_response_identity_is_discarded_with_retried_attempt() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let unknown = ProtocolWireEvent::json(
        "openai",
        Some("response.future_event".to_owned()),
        serde_json::json!({"type": "response.future_event", "opaque": true}),
    )
    .expect("wire event");
    let (coordinator, store, provider) = coordinator(vec![
        Script::ObservedStream {
            account_id: "acct_first",
            items: vec![
                Ok(ProviderEvent::wire(unknown)),
                Err(
                    ProviderError::new(ProviderErrorKind::Unavailable, UpstreamSendState::Sent)
                        .with_replay_safe(),
                ),
            ],
        },
        Script::Stream {
            account_id: "acct_second",
            items: complete_stream(None),
        },
    ]);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .expect("start execution");

    block_on(session.collect_uncommitted()).expect("retry response");
    block_on(session.commit_downstream(Some(200))).expect("commit winning response");

    assert_eq!(provider.contexts.lock().expect("contexts lock").len(), 2);
    assert!(provider.scripts.lock().expect("scripts lock").is_empty());
    let state = store.state.lock().expect("store lock");
    assert_eq!(state.intermediate_failures, 1);
    assert_eq!(state.finalizations[0].outcome, ExecutionOutcome::Succeeded);
}

#[test]
fn discarded_attempt_observation_does_not_leak_into_retry_result() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let first_observation = ProviderResponseObservation::new(
        UpstreamTransport::new("websocket").expect("first transport"),
    )
    .with_http_version(UpstreamHttpVersion::Http11)
    .with_status_code(503)
    .with_request_id(OpaqueUpstreamValue::new("discarded-request"))
    .with_timings(ProviderResponseTimings {
        transport_decision_wait_ms: Some(7),
        connect_ms: Some(11),
        headers_ms: Some(13),
        first_event_ms: Some(987_654),
        provider_processing_ms: Some(41),
        upstream_response_ms: Some(7_000),
        upstream_api_overhead_ms: Some(120.25),
        upstream_engine_ms: Some(6400.0),
        upstream_model_ttft_ms: Some(0.0),
        upstream_model_generation_ms: Some(1.75),
        upstream_pre_visible_inference_ms: Some(1.25),
        ..ProviderResponseTimings::default()
    });
    let second_observation = ProviderResponseObservation::new(
        UpstreamTransport::new("http_sse").expect("second transport"),
    )
    .with_http_version(UpstreamHttpVersion::Http2)
    .with_status_code(200)
    .with_request_id(OpaqueUpstreamValue::new("winning-request"));
    let mut second_items = vec![Ok(ProviderEvent::observation(second_observation))];
    second_items.extend(
        complete_stream(None)
            .into_iter()
            .map(canonical_provider_event),
    );
    let (coordinator, store, provider) = coordinator(vec![
        Script::ObservedStream {
            account_id: "acct_first",
            items: vec![
                Ok(ProviderEvent::observation(first_observation)),
                Err(
                    ProviderError::new(ProviderErrorKind::Unavailable, UpstreamSendState::Sent)
                        .with_status(504)
                        .with_upstream_request_id(OpaqueUpstreamValue::new("discarded-error"))
                        .with_replay_safe()
                        .with_diagnostic(
                            gateway_core::error::ProviderDiagnostic::new(
                                "response event idle timeout after 300s",
                            )
                            .with_classification("receive", "receive_idle_timeout"),
                        ),
                ),
            ],
        },
        Script::ObservedStream {
            account_id: "acct_second",
            items: second_items,
        },
    ]);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .expect("start execution");

    block_on(session.collect_uncommitted()).expect("retry response");
    block_on(session.commit_downstream(Some(200))).expect("commit response");

    let state = store.state.lock().expect("store lock");
    let finalization = &state.finalizations[0];
    let trace: Value =
        serde_json::from_str(finalization.diagnostic_trace_json.as_deref().unwrap()).unwrap();
    let events = trace["events"].as_array().unwrap();
    assert!(
        events
            .iter()
            .any(|event| event["stage"] == "attempt.failed" && event["attemptIndex"] == 1)
    );
    assert!(
        events
            .iter()
            .any(|event| event["stage"] == "attempt.started" && event["attemptIndex"] == 2)
    );
    let failed = events
        .iter()
        .find(|event| event["stage"] == "attempt.failed")
        .unwrap();
    assert_eq!(
        failed["data"]["diagnostic"],
        serde_json::json!({
            "stage": "receive", "code": "receive_idle_timeout", "message": "response event idle timeout after 300s"
        })
    );
    assert_eq!(events.last().unwrap()["stage"], "request.finished");

    assert_eq!(finalization.upstream_transport.as_deref(), Some("http_sse"));
    assert_eq!(finalization.http_version.as_deref(), Some("HTTP/2"));
    assert_eq!(
        finalization.upstream_request_id.as_deref(),
        Some("winning-request")
    );
    assert_eq!(finalization.upstream_status_code, Some(200));
    assert_eq!(finalization.transport_decision_wait_ms, None);
    assert_eq!(finalization.connect_ms, None);
    assert_eq!(finalization.headers_ms, None);
    assert_eq!(finalization.provider_processing_ms, None);
    assert_eq!(finalization.upstream_response_ms, None);
    assert_eq!(finalization.upstream_api_overhead_ms, None);
    assert_eq!(finalization.upstream_engine_ms, None);
    assert_eq!(finalization.upstream_model_ttft_ms, None);
    assert_eq!(finalization.upstream_model_generation_ms, None);
    assert_eq!(finalization.upstream_pre_visible_inference_ms, None);
    let contexts = provider.contexts.lock().unwrap();
    assert_eq!(contexts.len(), 2);
    assert_eq!(
        contexts[0].timing_started_at(),
        contexts[1].timing_started_at()
    );
    assert_eq!(finalization.first_event_ms, None);
    assert_eq!(state.intermediate_status_codes, vec![Some(504)]);
    assert_eq!(
        state.intermediate_request_ids,
        vec![Some("discarded-error".to_owned())]
    );
}

#[test]
fn websocket_success_keeps_client_http_status_absent() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let (coordinator, store, _) = coordinator(vec![Script::Stream {
        account_id: "acct_one",
        items: complete_stream(None),
    }]);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .expect("start execution");

    block_on(session.collect_uncommitted()).expect("collect response");
    block_on(session.commit_downstream(None)).expect("commit WebSocket response");

    let state = store.state.lock().expect("store lock");
    assert_eq!(state.committed_statuses, vec![None]);
    assert_eq!(state.finalizations[0].client_status_code, None);
}

#[test]
fn success_without_response_observation_persists_no_upstream_status() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let (coordinator, store, _) = coordinator(vec![Script::Stream {
        account_id: "acct_one",
        items: complete_stream(None),
    }]);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .expect("start execution");

    block_on(session.collect_uncommitted()).expect("collect response");
    block_on(session.commit_downstream(Some(200))).expect("commit response");

    let state = store.state.lock().expect("store lock");
    assert_eq!(state.finalizations[0].outcome, ExecutionOutcome::Succeeded);
    assert_eq!(state.finalizations[0].upstream_status_code, None);
}

#[test]
fn missing_attempt_is_classified_internal_not_no_available_provider() {
    assert_eq!(
        gateway_error_from_engine(&EngineError::EmptyRoutingPlan).kind(),
        GatewayErrorKind::NoAvailableProvider
    );
    assert_eq!(
        gateway_error_from_engine(&EngineError::NoActiveAttempt).kind(),
        GatewayErrorKind::Internal
    );
}

#[test]
fn authenticated_native_continuation_reaches_every_attempt_context() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let (coordinator, _, provider) = coordinator(vec![Script::Stream {
        account_id: "acct_one",
        items: complete_stream(None),
    }]);
    let continuation = NativeContinuationPin::new(
        PreviousResponseId::new("previous-secret-id"),
        PreviousResponseId::new("provider-native-id"),
        ClientApiKeyId::new("key_client_1").expect("client key"),
        ProviderKind::new("openai").expect("provider"),
        ProviderAccountId::new("acct_one").expect("account"),
    );

    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        Some(ContinuationBinding::Pinned(continuation)),
        CancellationToken::new(),
    ))
    .expect("start execution");
    let _events = block_on(session.collect_uncommitted()).expect("collect response");
    block_on(session.commit_downstream(Some(200))).expect("commit response");

    let contexts = provider.contexts.lock().expect("contexts lock");
    assert_eq!(
        contexts[0]
            .continuation()
            .expect("continuation")
            .pinned()
            .expect("pinned continuation")
            .previous_response_id()
            .as_str(),
        "previous-secret-id"
    );
    assert_eq!(
        contexts[0]
            .continuation()
            .expect("continuation")
            .pinned()
            .expect("pinned continuation")
            .upstream_response_id()
            .as_str(),
        "provider-native-id"
    );
    let owner = contexts[0]
        .account_state_owner()
        .expect("continuation account-state owner");
    assert!(owner.matches(
        &ProviderKind::new("openai").expect("provider"),
        &ProviderAccountId::new("acct_one").expect("account"),
    ));
}

#[test]
fn streaming_native_continuation_delivers_started_event_before_later_output() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let (coordinator, _, _) = coordinator(vec![Script::Stream {
        account_id: "acct_one",
        items: complete_stream(None),
    }]);
    let continuation = NativeContinuationPin::new(
        PreviousResponseId::new("previous-response"),
        PreviousResponseId::new("upstream-response"),
        ClientApiKeyId::new("key_client_1").expect("client key"),
        ProviderKind::new("openai").expect("provider"),
        ProviderAccountId::new("acct_one").expect("account"),
    );
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        Some(ContinuationBinding::Pinned(continuation)),
        CancellationToken::new(),
    ))
    .expect("start execution");

    let first = block_on(session.next_event())
        .expect("first event")
        .expect("started event");
    assert_eq!(
        first.commit_requirement(),
        CommitRequirement::CommitBeforeDelivery
    );
    let events = first.into_provider_events();
    assert!(matches!(
        events.as_slice(),
        [event]
            if matches!(event.canonical_facts(), [GatewayEvent::Started(_)])
    ));

    block_on(session.commit_downstream(Some(200))).expect("commit started event");
    while block_on(session.next_event())
        .expect("remaining event")
        .is_some()
    {}
}

#[test]
fn native_continuation_uses_provider_defined_owner_then_cross_account_recovery() {
    let Operation::Generate(generate) = generate_operation() else {
        panic!("generate operation");
    };
    let mut payload = Map::new();
    payload.insert("transcript".to_owned(), Value::Array(Vec::new()));
    let operation = Operation::Generate(generate.with_provider_session_state(
        ProviderSessionState::new("openai", payload).expect("provider session state"),
    ));
    let route_plan = plan(&operation);
    let (coordinator, _, provider) = coordinator(vec![
        Script::Stream {
            account_id: "acct_one",
            items: vec![
                Ok(GatewayEvent::Started(ResponseMeta::new(
                    "response-native",
                    "gpt-5",
                ))),
                Err(
                    ProviderError::new(ProviderErrorKind::Unavailable, UpstreamSendState::Sent)
                        .with_continuation_failure(ContinuationFailure::HistoryUnavailable)
                        .with_continuation_recovery_disposition(
                            ContinuationRecoveryDisposition::ProviderReplayAllowed,
                        )
                        .with_replay_safe(),
                ),
            ],
        },
        Script::Stream {
            account_id: "acct_one",
            items: vec![Err(ProviderError::new(
                ProviderErrorKind::Transport,
                UpstreamSendState::NotSent,
            )
            .with_replay_safe())],
        },
        Script::Stream {
            account_id: "acct_two",
            items: complete_stream(None),
        },
    ]);
    let continuation = NativeContinuationPin::new(
        PreviousResponseId::new("previous-secret-id"),
        PreviousResponseId::new("provider-native-id"),
        ClientApiKeyId::new("key_client_1").expect("client key"),
        ProviderKind::new("openai").expect("provider"),
        ProviderAccountId::new("acct_one").expect("account"),
    );

    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        Some(ContinuationBinding::Pinned(continuation)),
        CancellationToken::new(),
    ))
    .expect("start execution");
    block_on(session.collect_uncommitted()).expect("provider-defined recovery succeeds");
    block_on(session.commit_downstream(Some(200))).expect("commit response");

    let contexts = provider.contexts.lock().expect("contexts lock");
    assert_eq!(contexts.len(), 3);
    assert_eq!(
        contexts[0].continuation_attempt(),
        ContinuationAttempt::Native
    );
    assert_eq!(
        contexts[1].continuation_attempt(),
        ContinuationAttempt::ReplayOwner
    );
    assert_eq!(
        contexts[2].continuation_attempt(),
        ContinuationAttempt::ReplayAny
    );
    assert!(
        contexts[2]
            .excluded_accounts()
            .contains(&ProviderAccountId::new("acct_one").expect("account"))
    );
}

#[test]
fn native_capacity_above_wait_limit_rotates_before_requesting_client_replay() {
    use OverloadWaitAction::{ReturnError, SwitchAccount};
    for (seconds, replacement, rotations, committed_prelude, action, expected_attempts) in [
        (309, true, 1, false, SwitchAccount, 2),
        (317, true, 1, true, SwitchAccount, 2),
        (309, false, 1, false, SwitchAccount, 2),
        (240, true, 1, false, SwitchAccount, 1),
        (309, true, 0, false, SwitchAccount, 1),
        (309, true, 1, false, ReturnError, 1),
        (317, true, 1, true, ReturnError, 1),
    ] {
        let Operation::Generate(generate) = generate_operation() else {
            unreachable!()
        };
        let operation =
            Operation::Generate(generate.with_provider_session_state(
                ProviderSessionState::new("openai", Map::new()).unwrap(),
            ));
        let route_plan = plan_with_settings(
            &operation,
            AccountSelectionPolicy::new(RotationStrategy::Smart, NonZeroU32::MIN)
                .with_max_account_rotations(rotations),
            Default::default(),
            FastMode::Default,
            BTreeMap::new(),
            |settings| settings.with_overload_retry(action, vec![0]),
        );
        let original_body = json!({"error": {
            "code": "server_is_overloaded",
            "headers": {"retry-after": seconds.to_string(), "retry-after-ms": (seconds * 1000).to_string()}
        }}).to_string();
        let original = transient_rejection()
            .with_retry_after(Duration::from_secs(seconds))
            .with_raw_upstream_error(gateway_core::error::RawUpstreamError::new(
                original_body.clone(),
            ))
            .with_continuation_recovery_disposition(
                ContinuationRecoveryDisposition::ClientReplayRequired,
            );
        let original = if committed_prelude {
            let event = json!({"type":"response.failed", "response":{"error":{
                "headers":{"Retry-After":seconds.to_string(), "Retry-After-Ms":"317001", "x-private":"omit"}
            }}});
            original.with_atomic_client_events(vec![ProviderEvent::wire(
                ProtocolWireEvent::json("openai", Some("response.failed".to_owned()), event)
                    .unwrap(),
            )])
        } else {
            original.with_client_visible_upstream_response(
                ClientVisibleUpstreamResponse::new(503, None, Bytes::from(original_body.clone()))
                    .with_headers(vec![gateway_core::event::ProviderResponseHeader::new(
                        "Retry-After-Ms",
                        Bytes::from_static(b"309001"),
                    )]),
            )
        };
        let recovery = if replacement {
            ProviderError::new(
                ProviderErrorKind::ContinuationRecoveryRequired,
                UpstreamSendState::NotSent,
            )
            .with_client_visible_upstream_response(ClientVisibleUpstreamResponse::new(
                400,
                None,
                Bytes::from_static(b"{}"),
            ))
            .with_continuation_unavailable_reason("account_rotated")
            .with_continuation_recovery_disposition(
                ContinuationRecoveryDisposition::ClientReplayRequired,
            )
            .with_client_visible_upstream_error(ClientVisibleUpstreamError::new(
                "Resend full history.",
                Some("previous_response_not_found".to_owned()),
                Some("invalid_request_error".to_owned()),
            ))
        } else {
            ProviderError::new(
                ProviderErrorKind::NoEligibleAccount,
                UpstreamSendState::NotSent,
            )
        };
        let mut items = Vec::new();
        if committed_prelude {
            items.push(Ok(ProviderEvent::canonical(GatewayEvent::Started(
                ResponseMeta::new("response-1", "gpt-5"),
            ))
            .with_replayable_prelude()));
        }
        items.push(Err(original));
        let (coordinator, store, provider) = coordinator(vec![
            Script::ObservedStream {
                account_id: "acct_one",
                items,
            },
            Script::Error(recovery),
        ]);
        let continuation = NativeContinuationPin::new(
            PreviousResponseId::new("client-previous"),
            PreviousResponseId::new("upstream-previous"),
            ClientApiKeyId::new("key_client_1").unwrap(),
            ProviderKind::new("openai").unwrap(),
            ProviderAccountId::new("acct_one").unwrap(),
        )
        .with_scope(gateway_core::engine::continuation::NativeContinuationScope::ConnectionLocal);
        let mut session = block_on(coordinator.start(
            model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
            operation,
            route_plan,
            None,
            Some(ContinuationBinding::Pinned(continuation)),
            CancellationToken::new(),
        ))
        .unwrap();
        if committed_prelude {
            block_on(session.next_event()).unwrap().unwrap();
            block_on(session.commit_downstream(Some(200))).unwrap();
        }
        if committed_prelude && action == ReturnError {
            // 响应头已提交时，直接交付上游原始失败事件
            let batch = block_on(session.next_event()).unwrap().unwrap();
            assert_eq!(
                batch.commit_requirement(),
                CommitRequirement::AlreadyCommitted
            );
            let events = batch.into_provider_events();
            assert_eq!(events.len(), 1);
            let failed = events[0].wire_event().unwrap();
            assert_eq!(failed.event_type(), Some("response.failed"));
            assert_eq!(
                failed.data()["response"]["error"]["headers"]["Retry-After"],
                seconds.to_string()
            );
        }
        let mut next = Box::pin(session.next_event());
        let std::task::Poll::Ready(Err(EngineError::Provider(error))) =
            block_on(async { futures::poll!(&mut next) })
        else {
            panic!("native capacity recovery must not wait on the old account");
        };
        drop(next);
        assert_eq!(error.kind(), ProviderErrorKind::UpstreamCapacityUnavailable);
        assert_eq!(error.send_state(), UpstreamSendState::Sent);
        assert_eq!(error.retry_after(), Some(Duration::from_secs(seconds)));
        assert_eq!(error.raw_upstream_error().unwrap().as_str(), original_body);
        assert_eq!(
            error
                .client_visible_upstream_error()
                .and_then(|detail| detail.code()),
            (replacement && expected_attempts == 2).then_some("previous_response_not_found")
        );
        assert_eq!(
            error.continuation_unavailable_reason(),
            (replacement && expected_attempts == 2).then_some("account_rotated")
        );
        if replacement && expected_attempts == 2 {
            let response = error.client_visible_upstream_response().unwrap();
            assert_eq!(response.status(), 400);
            let headers: Vec<_> = response
                .headers()
                .iter()
                .map(|header| (header.name().to_ascii_lowercase(), header.value().as_ref()))
                .collect();
            assert_eq!(
                headers,
                vec![
                    ("retry-after".to_owned(), seconds.to_string().as_bytes()),
                    (
                        "retry-after-ms".to_owned(),
                        if committed_prelude {
                            b"317001"
                        } else {
                            b"309001"
                        }
                    ),
                ]
            );
        }
        let contexts = provider.contexts.lock().unwrap();
        assert_eq!(contexts.len(), expected_attempts);
        if contexts.len() == 2 {
            assert_eq!(
                contexts[1].continuation_attempt(),
                ContinuationAttempt::RotateForClientReplay(ClientReplayTrigger::RetryAfterExceeded)
            );
            assert!(
                contexts[1]
                    .excluded_accounts()
                    .contains(&ProviderAccountId::new("acct_one").unwrap())
            );
            assert!(contexts[1].required_account().is_none());
        }
        let state = store.state.lock().unwrap();
        let finalization = &state.finalizations[0];
        assert_eq!(finalization.attempt_count, 1);
        assert_eq!(
            finalization.outcome,
            if committed_prelude {
                ExecutionOutcome::Incomplete
            } else {
                ExecutionOutcome::Failed
            }
        );
    }
}

#[test]
fn native_queue_timeout_requests_full_history_only_after_replacement_admission() {
    use ProviderErrorKind::{ConcurrencyQueueFull, ConcurrencyQueueTimeout, NoEligibleAccount};
    for (kind, replay_allowed, rotations, spare, expected_selections) in [
        (ConcurrencyQueueTimeout, true, 1, true, 2),
        (ConcurrencyQueueTimeout, true, 1, false, 2),
        (ConcurrencyQueueTimeout, true, 0, true, 1),
        (ConcurrencyQueueTimeout, false, 1, true, 1),
        (ConcurrencyQueueFull, true, 1, true, 1),
    ] {
        let Operation::Generate(generate) = generate_operation() else {
            unreachable!()
        };
        let operation =
            Operation::Generate(generate.with_provider_session_state(
                ProviderSessionState::new("openai", Map::new()).unwrap(),
            ));
        let plan = plan_with_policy(
            &operation,
            AccountSelectionPolicy::new(RotationStrategy::Smart, NonZeroU32::MIN)
                .with_max_account_rotations(rotations),
        );
        let mut original = ProviderError::new(kind, UpstreamSendState::NotSent);
        if replay_allowed {
            original = original.with_continuation_recovery_disposition(
                ContinuationRecoveryDisposition::ClientReplayRequired,
            );
        }
        let replacement = if spare {
            ProviderError::responses_replay_required("account_rotated", UpstreamSendState::NotSent)
        } else {
            ProviderError::new(NoEligibleAccount, UpstreamSendState::NotSent)
        };
        let (coordinator, store, provider) =
            coordinator(vec![Script::Error(original), Script::Error(replacement)]);
        let owner = ProviderAccountId::new("acct_one").unwrap();
        let pin = NativeContinuationPin::new(
            PreviousResponseId::new("client-previous"),
            PreviousResponseId::new("upstream-previous"),
            ClientApiKeyId::new("key_client_1").unwrap(),
            ProviderKind::new("openai").unwrap(),
            owner.clone(),
        );
        let mut session = block_on(coordinator.start(
            model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
            operation,
            plan,
            None,
            Some(ContinuationBinding::Pinned(pin)),
            CancellationToken::new(),
        ))
        .unwrap();
        let Err(EngineError::Provider(error)) = block_on(session.collect_uncommitted()) else {
            panic!("expected a local selection error");
        };
        assert_eq!(error.kind(), kind);
        assert_eq!(error.send_state(), UpstreamSendState::NotSent);
        assert_eq!(
            error.client_visible_upstream_error().and_then(|e| e.code()),
            (spare && expected_selections == 2).then_some("previous_response_not_found")
        );
        let contexts = provider.contexts.lock().unwrap();
        assert_eq!(contexts.len(), expected_selections);
        if let Some(probe) = contexts.get(1) {
            assert_eq!(
                probe.continuation_attempt(),
                ContinuationAttempt::RotateForClientReplay(
                    ClientReplayTrigger::AccountQueueTimeout
                )
            );
            assert!(probe.excluded_accounts().contains(&owner));
        }
        assert_eq!(
            store.state.lock().unwrap().finalizations[0].attempt_count,
            0
        );
    }
}

#[test]
fn native_continuation_client_replay_required_is_terminal() {
    for (kind, send_state) in [
        (
            ProviderErrorKind::ContinuationRecoveryRequired,
            UpstreamSendState::NotSent,
        ),
        (
            ProviderErrorKind::QuotaExhausted,
            UpstreamSendState::NotSent,
        ),
        (ProviderErrorKind::QuotaExhausted, UpstreamSendState::Sent),
    ] {
        let Operation::Generate(generate) = generate_operation() else {
            panic!("generate operation");
        };
        let operation = Operation::Generate(generate.with_provider_session_state(
            ProviderSessionState::new("openai", Map::new()).expect("provider session state"),
        ));
        let route_plan = plan(&operation);
        let (coordinator, store, provider) = coordinator(vec![
            Script::Stream {
                account_id: "acct_one",
                items: vec![Err(ProviderError::new(kind, send_state)
                    .with_replay_safe()
                    .with_continuation_failure(ContinuationFailure::HistoryUnavailable)
                    .with_continuation_recovery_disposition(
                        ContinuationRecoveryDisposition::ClientReplayRequired,
                    ))],
            },
            Script::Stream {
                account_id: "acct_one",
                items: complete_stream(None),
            },
        ]);
        let continuation = NativeContinuationPin::new(
            PreviousResponseId::new("previous-secret-id"),
            PreviousResponseId::new("provider-native-id"),
            ClientApiKeyId::new("key_client_1").expect("client key"),
            ProviderKind::new("openai").expect("provider"),
            ProviderAccountId::new("acct_one").expect("account"),
        );

        let mut session = block_on(coordinator.start(
            model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
            operation,
            route_plan,
            None,
            Some(ContinuationBinding::Pinned(continuation)),
            CancellationToken::new(),
        ))
        .expect("start execution");
        let error = block_on(session.collect_uncommitted())
            .expect_err("client replay requirement must stop proxy recovery");

        assert!(matches!(error, EngineError::Provider(_)));
        let contexts = provider.contexts.lock().expect("contexts lock");
        assert_eq!(contexts.len(), 1);
        assert_eq!(
            contexts[0].continuation_attempt(),
            ContinuationAttempt::Native
        );
        let state = store.state.lock().expect("store lock");
        assert_eq!(state.intermediate_failures, 0);
        assert_eq!(state.finalizations[0].attempt_count, 1);
        assert_eq!(state.finalizations[0].outcome, ExecutionOutcome::Failed);
        assert_eq!(state.finalizations[0].send_state, send_state);
    }
}

#[test]
fn native_continuation_exact_retry_keeps_scope_and_account() {
    let Operation::Generate(generate) = generate_operation() else {
        panic!("generate operation");
    };
    let operation = Operation::Generate(generate.with_provider_session_state(
        ProviderSessionState::new("openai", Map::new()).expect("provider session state"),
    ));
    let route_plan = plan(&operation);
    let (coordinator, _, provider) = coordinator(vec![
        Script::Stream {
            account_id: "acct_one",
            items: vec![Err(ProviderError::new(
                ProviderErrorKind::Unavailable,
                UpstreamSendState::NotSent,
            )
            .with_continuation_failure(ContinuationFailure::Busy)
            .with_continuation_recovery_disposition(
                ContinuationRecoveryDisposition::RetryExactConnection,
            ))],
        },
        Script::Stream {
            account_id: "acct_one",
            items: complete_stream(None),
        },
    ]);
    let account = ProviderAccountId::new("acct_one").expect("account");
    let continuation = NativeContinuationPin::new(
        PreviousResponseId::new("previous-secret-id"),
        PreviousResponseId::new("provider-native-id"),
        ClientApiKeyId::new("key_client_1").expect("client key"),
        ProviderKind::new("openai").expect("provider"),
        account.clone(),
    );

    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        Some(ContinuationBinding::Pinned(continuation)),
        CancellationToken::new(),
    ))
    .expect("start execution");
    block_on(session.collect_uncommitted()).expect("exact continuation retry succeeds");
    block_on(session.commit_downstream(Some(200))).expect("commit response");

    let contexts = provider.contexts.lock().expect("contexts lock");
    assert_eq!(contexts.len(), 2);
    assert!(
        contexts
            .iter()
            .all(|context| context.continuation_attempt() == ContinuationAttempt::Native)
    );
    assert_eq!(contexts[1].required_account(), Some(&account));
}

#[test]
fn unavailable_native_continuation_uses_provider_recovery_with_the_configured_account_policy() {
    for (kind, rotations) in [
        (ProviderErrorKind::NoEligibleAccount, 1),
        (ProviderErrorKind::AccountPoolQuotaExhausted, 0),
        (ProviderErrorKind::QuotaExhausted, 0),
    ] {
        let Operation::Generate(generate) = generate_operation() else {
            panic!("generate operation");
        };
        let operation = Operation::Generate(generate.with_provider_session_state(
            ProviderSessionState::new("openai", Map::new()).expect("provider session state"),
        ));
        let policy = AccountSelectionPolicy::new(
            RotationStrategy::RoundRobin,
            NonZeroU32::new(2).expect("account concurrency"),
        );
        let route_plan = plan_with_policy(&operation, policy.with_max_account_rotations(rotations));
        let (coordinator, store, provider) = coordinator(vec![
            Script::Error(ProviderError::new(kind, UpstreamSendState::NotSent)),
            Script::Stream {
                account_id: "acct_two",
                items: complete_stream(None),
            },
        ]);
        let original = ProviderAccountId::new("acct_one").expect("account");
        let continuation = NativeContinuationPin::new(
            PreviousResponseId::new("previous-response"),
            PreviousResponseId::new("upstream-response"),
            ClientApiKeyId::new("key_client_1").expect("client key"),
            ProviderKind::new("openai").expect("provider"),
            original.clone(),
        );

        let mut session = block_on(coordinator.start(
            model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
            operation,
            route_plan,
            None,
            Some(ContinuationBinding::Pinned(continuation)),
            CancellationToken::new(),
        ))
        .expect("start execution");
        block_on(session.collect_uncommitted()).expect("provider-defined recovery succeeds");
        block_on(session.commit_downstream(Some(200))).expect("commit response");

        let contexts = provider.contexts.lock().expect("contexts lock");
        assert_eq!(contexts.len(), 2);
        assert_eq!(
            contexts[0].continuation_attempt(),
            ContinuationAttempt::Native
        );
        assert_eq!(
            contexts[1].continuation_attempt(),
            ContinuationAttempt::ReplayAny
        );
        assert_eq!(
            contexts[1].account_selection_policy().strategy(),
            RotationStrategy::RoundRobin
        );
        assert!(contexts[1].excluded_accounts().contains(&original));
        let state = store.state.lock().expect("store lock");
        assert_eq!(state.attempts.len(), 1);
        assert_eq!(state.finalizations[0].outcome, ExecutionOutcome::Succeeded);
    }
}

#[test]
fn continuation_history_failure_without_replay_proof_is_delivered_without_hidden_retry() {
    let Operation::Generate(generate) = generate_operation() else {
        panic!("generate operation");
    };
    let operation = Operation::Generate(generate.with_provider_session_state(
        ProviderSessionState::new("openai", Map::new()).expect("provider session state"),
    ));
    let route_plan = plan(&operation);
    let (coordinator, _, provider) = coordinator(vec![
        Script::ObservedStream {
            account_id: "acct_one",
            items: vec![Err(atomic_history_unavailable("response-history-missing"))],
        },
        Script::Stream {
            account_id: "acct_two",
            items: complete_stream(None),
        },
    ]);
    let continuation = NativeContinuationPin::new(
        PreviousResponseId::new("previous-response"),
        PreviousResponseId::new("upstream-response"),
        ClientApiKeyId::new("key_client_1").expect("client key"),
        ProviderKind::new("openai").expect("provider"),
        ProviderAccountId::new("acct_one").expect("account"),
    );
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        Some(ContinuationBinding::Pinned(continuation)),
        CancellationToken::new(),
    ))
    .expect("start execution");

    let terminal = block_on(session.next_event())
        .expect("history failure remains deliverable")
        .expect("terminal history failure batch");
    assert_eq!(
        terminal.commit_requirement(),
        CommitRequirement::CommitBeforeDelivery
    );
    let events = terminal.into_provider_events();
    let failure = events
        .iter()
        .filter_map(ProviderEvent::wire_event)
        .find(|wire| wire.event_type() == Some("response.failed"))
        .expect("raw response.failed event");
    assert_eq!(
        failure
            .data()
            .pointer("/response/error/code")
            .and_then(Value::as_str),
        Some("previous_response_not_found")
    );
    block_on(session.commit_downstream(Some(200))).expect("commit terminal history failure");
    assert!(matches!(
        block_on(session.next_event()),
        Err(EngineError::Provider(_))
    ));

    let contexts = provider.contexts.lock().expect("contexts lock");
    assert_eq!(contexts.len(), 1);
    assert_eq!(
        contexts[0].continuation_attempt(),
        ContinuationAttempt::Native
    );
}

#[test]
fn recovery_probe_reaches_provider_with_read_only_account() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let (coordinator, _, provider) = coordinator(vec![Script::Stream {
        account_id: "acct_required",
        items: complete_stream(None),
    }]);
    let required = ProviderAccountId::new("acct_required").expect("account id");
    let mut session = block_on(coordinator.start_diagnostic(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        AccountProbeTarget::FreezeRecovery(required.clone()),
        None,
        CancellationToken::new(),
    ))
    .expect("start execution");
    block_on(session.collect_uncommitted()).expect("required account succeeds");
    block_on(session.commit_downstream(Some(200))).expect("commit response");

    let contexts = provider.contexts.lock().expect("contexts lock");
    assert_eq!(contexts.len(), 1);
    assert_eq!(contexts[0].required_account(), Some(&required));
    assert!(contexts[0].is_diagnostic_required_account());
    assert!(
        !contexts[0]
            .account_eligibility()
            .allows_account_state_mutation(true)
    );
}

#[test]
fn model_calls_cannot_skip_account_scope_by_omitting_metadata() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let (coordinator, store, provider) = coordinator(vec![Script::WithoutAccount]);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .unwrap();
    assert!(matches!(
        block_on(session.next_event()),
        Err(EngineError::ProviderMetadataMismatch)
    ));
    assert_eq!(provider.contexts.lock().unwrap().len(), 1);
    let state = store.state.lock().unwrap();
    assert!(state.attempts.is_empty());
    assert_eq!(state.finalizations.len(), 1);
    assert_eq!(state.finalizations[0].attempt_count, 0);
    assert_eq!(
        state.finalizations[0].send_state,
        UpstreamSendState::NotSent
    );
}

#[test]
fn provider_metadata_for_another_account_fails_closed() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let (coordinator, store, provider) = coordinator(vec![
        Script::Stream {
            account_id: "acct_wrong",
            items: complete_stream(None),
        },
        Script::Stream {
            account_id: "acct_required",
            items: complete_stream(None),
        },
    ]);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        Some(ProviderAccountId::new("acct_required").expect("account id")),
        None,
        CancellationToken::new(),
    ))
    .expect("start execution");
    let error = block_on(session.collect_uncommitted())
        .expect_err("different account metadata must fail closed");

    let trace = session.trace().snapshot().unwrap();
    assert!(trace["stageCounts"]["account.selected"].is_null());
    assert!(matches!(
        error,
        gateway_core::engine::EngineError::RequiredAccountMismatch
    ));
    assert_eq!(provider.contexts.lock().expect("contexts lock").len(), 1);
    assert_eq!(provider.scripts.lock().expect("scripts lock").len(), 1);
    let state = store.state.lock().expect("store lock");
    assert!(state.attempts.is_empty());
    assert_eq!(state.created, 1);
    assert_eq!(state.finalizations.len(), 1);
    assert_eq!(state.finalizations[0].attempt_count, 0);
    assert_eq!(
        state.finalizations[0].send_state,
        UpstreamSendState::NotSent
    );
    assert_eq!(
        state.finalizations[0].error_kind,
        Some(GatewayErrorKind::Internal)
    );
}

#[test]
fn required_account_disables_account_retry_after_stream_creation() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let (coordinator, store, provider) = coordinator(vec![
        Script::Stream {
            account_id: "acct_required",
            items: vec![Err(ProviderError::new(
                ProviderErrorKind::Unavailable,
                UpstreamSendState::NotSent,
            )
            .with_replay_safe())],
        },
        Script::Stream {
            account_id: "acct_other",
            items: complete_stream(None),
        },
    ]);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        Some(ProviderAccountId::new("acct_required").expect("account id")),
        None,
        CancellationToken::new(),
    ))
    .expect("start execution");
    let error = block_on(session.collect_uncommitted())
        .expect_err("required account must not rotate after failure");

    assert!(matches!(
        error,
        gateway_core::engine::EngineError::Provider(_)
    ));
    assert_eq!(provider.contexts.lock().expect("contexts lock").len(), 1);
    assert_eq!(provider.scripts.lock().expect("scripts lock").len(), 1);
    let state = store.state.lock().expect("store lock");
    assert_eq!(state.attempts.len(), 1);
    assert_eq!(state.intermediate_failures, 0);
    assert_eq!(state.finalizations[0].outcome, ExecutionOutcome::Failed);
}

#[test]
fn finalization_uses_the_latest_reported_cost_or_falls_back_to_calculated_cost() {
    let reported = |ticks| {
        GatewayEvent::ProviderCost(
            ProviderReportedCost::from_usd_ticks(ticks).expect("reported cost"),
        )
    };
    let calculated = |ticks| {
        GatewayEvent::CalculatedCost(
            CalculatedCost::from_usd_ticks(ticks).expect("calculated cost"),
        )
    };
    for (costs, source, ticks) in [
        (
            vec![reported(10), reported(25)],
            CostSource::ProviderReported,
            25,
        ),
        (vec![calculated(123)], CostSource::Calculated, 123),
        (
            vec![calculated(10), reported(25), calculated(999)],
            CostSource::ProviderReported,
            25,
        ),
    ] {
        let operation = generate_operation();
        let route_plan = plan(&operation);
        let mut items = complete_stream(None);
        items.splice(1..1, costs.into_iter().map(Ok));
        let (coordinator, store, _) = coordinator(vec![Script::Stream {
            account_id: "acct_one",
            items,
        }]);
        let mut session = block_on(coordinator.start(
            model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
            operation,
            route_plan,
            None,
            None,
            CancellationToken::new(),
        ))
        .expect("start execution");
        block_on(session.collect_uncommitted()).expect("collect response");
        block_on(session.commit_downstream(Some(200))).expect("commit response");
        let state = store.state.lock().expect("store lock");
        let finalization = &state.finalizations[0];
        assert_eq!(
            (finalization.cost_source, finalization.cost_ticks),
            (source, Some(ticks))
        );
    }
}

#[test]
fn discarded_attempt_cost_never_leaks_into_retry_result() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let (coordinator, store, _) = coordinator(vec![
        Script::Stream {
            account_id: "acct_first",
            items: vec![
                Ok(GatewayEvent::Started(ResponseMeta::new(
                    "discarded",
                    "gpt-5",
                ))),
                Ok(GatewayEvent::CalculatedCost(
                    CalculatedCost::from_usd_ticks(888).expect("discarded calculated cost"),
                )),
                Ok(GatewayEvent::ProviderCost(
                    ProviderReportedCost::from_usd_ticks(999).expect("discarded cost"),
                )),
                Err(
                    ProviderError::new(ProviderErrorKind::Unavailable, UpstreamSendState::Sent)
                        .with_replay_safe(),
                ),
            ],
        },
        Script::Stream {
            account_id: "acct_second",
            items: complete_stream(None),
        },
    ]);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .expect("start execution");
    block_on(session.collect_uncommitted()).expect("retry succeeds");
    block_on(session.commit_downstream(Some(200))).expect("commit response");
    let state = store.state.lock().expect("store lock");
    assert_eq!(state.finalizations[0].cost_source, CostSource::Unavailable);
    assert_eq!(state.finalizations[0].cost_ticks, None);
    assert_eq!(
        session.budget_charge().amount_usd.scaled(),
        999,
        "missing final usage cannot erase a charged retry"
    );
}

#[test]
fn key_budget_accumulates_only_observed_retry_costs() {
    for (first_cost, first_send, expected) in [
        (Some(999), UpstreamSendState::Sent, 1122),
        (
            Some(gateway_core::metering::Decimal::MAX.scaled()),
            UpstreamSendState::Sent,
            gateway_core::metering::Decimal::MAX.scaled(),
        ),
        (None, UpstreamSendState::Sent, 123),
        (None, UpstreamSendState::NotSent, 123),
    ] {
        let operation = generate_operation();
        let route_plan = plan(&operation);
        let mut first = Vec::new();
        if first_send != UpstreamSendState::NotSent {
            first.push(Ok(GatewayEvent::Started(ResponseMeta::new(
                "resp_first",
                "gpt-5",
            ))));
        }
        if let Some(cost) = first_cost {
            first.push(Ok(GatewayEvent::ProviderCost(
                ProviderReportedCost::from_usd_ticks(cost).unwrap(),
            )));
        }
        first.push(Err(ProviderError::new(
            ProviderErrorKind::Unavailable,
            first_send,
        )
        .with_replay_safe()));
        let (coordinator, _, _) = coordinator(vec![
            Script::Stream {
                account_id: "acct_first",
                items: first,
            },
            Script::Stream {
                account_id: "acct_second",
                items: vec![
                    Ok(GatewayEvent::Started(ResponseMeta::new(
                        "resp_done",
                        "gpt-5",
                    ))),
                    Ok(GatewayEvent::ProviderCost(
                        ProviderReportedCost::from_usd_ticks(123).unwrap(),
                    )),
                    Ok(GatewayEvent::Completed(ResponseMeta::new(
                        "resp_done",
                        "gpt-5",
                    ))),
                ],
            },
        ]);
        let mut session = block_on(coordinator.start(
            model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
            operation,
            route_plan,
            None,
            None,
            CancellationToken::new(),
        ))
        .unwrap();
        block_on(session.collect_uncommitted()).unwrap();
        block_on(session.commit_downstream(Some(200))).unwrap();
        let charge = session.budget_charge();
        assert_eq!(charge.amount_usd.scaled(), expected);
        assert_eq!(
            session.budget_charge().completed_at,
            charge.completed_at,
            "final settlement time stays stable"
        );
    }
}

#[test]
fn key_budget_settles_post_send_failures_from_observed_cost_without_replaying() {
    for send_state in [UpstreamSendState::Sent, UpstreamSendState::Ambiguous] {
        for cost in [None, Some(123)] {
            for committed in [false, true] {
                let operation = generate_operation();
                let route_plan = plan(&operation);
                let mut items = vec![Ok(GatewayEvent::Started(ResponseMeta::new(
                    "response-interrupted",
                    "gpt-5",
                )))];
                if let Some(cost) = cost {
                    items.push(Ok(GatewayEvent::ProviderCost(
                        ProviderReportedCost::from_usd_ticks(cost).unwrap(),
                    )));
                }
                items.push(Err(ProviderError::new(
                    ProviderErrorKind::Transport,
                    send_state,
                )));
                let (coordinator, _, provider) = coordinator(vec![Script::Stream {
                    account_id: "acct_first",
                    items,
                }]);
                let mut session = block_on(coordinator.start(
                    model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
                    operation,
                    route_plan,
                    None,
                    None,
                    CancellationToken::new(),
                ))
                .unwrap();
                if committed {
                    block_on(session.next_event()).unwrap().unwrap();
                    block_on(session.commit_downstream(Some(200))).unwrap();
                    loop {
                        match block_on(session.next_event()) {
                            Ok(Some(_)) => {}
                            Err(EngineError::Provider(_)) => break,
                            other => panic!("expected terminal transport error, got {other:?}"),
                        }
                    }
                } else {
                    assert!(matches!(
                        block_on(session.collect_uncommitted()),
                        Err(EngineError::Provider(_))
                    ));
                }
                assert!(session.is_finalized());
                assert_eq!(
                    session.budget_charge().amount_usd.scaled(),
                    cost.unwrap_or(0),
                    "send={send_state:?}, committed={committed}, cost={cost:?}"
                );
                assert_eq!(provider.contexts.lock().unwrap().len(), 1);
            }
        }
    }
}

#[test]
fn pre_commit_failure_excludes_account_and_retries_same_target() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let (coordinator, store, provider) = coordinator(vec![
        Script::Stream {
            account_id: "acct_first",
            items: vec![
                Ok(GatewayEvent::Started(ResponseMeta::new(
                    "discarded-response",
                    "gpt-5",
                ))),
                Err(
                    ProviderError::new(ProviderErrorKind::Unauthorized, UpstreamSendState::Sent)
                        .with_replay_safe(),
                ),
            ],
        },
        Script::Stream {
            account_id: "acct_second",
            items: complete_stream(None),
        },
    ]);

    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .expect("start execution");
    let events = block_on(session.collect_uncommitted()).expect("second account succeeds");
    assert_eq!(events.len(), 2);
    block_on(session.commit_downstream(Some(200))).expect("commit response");

    let contexts = provider.contexts.lock().expect("contexts lock");
    assert_eq!(contexts.len(), 2);
    assert!(contexts[0].account_state_owner().is_none());
    assert!(
        contexts[1]
            .account_state_owner()
            .is_some_and(|owner| owner.matches(
                &ProviderKind::new("openai").expect("provider"),
                &ProviderAccountId::new("acct_first").expect("account"),
            ))
    );
    assert!(
        contexts[1]
            .excluded_accounts()
            .contains(&ProviderAccountId::new("acct_first").expect("account id"))
    );
    assert_eq!(
        contexts[1].account_selection_policy().strategy(),
        RotationStrategy::Smart
    );
    let state = store.state.lock().expect("store lock");
    assert_eq!(state.created, 1);
    assert_eq!(state.attempts.len(), 2);
    assert_eq!(state.intermediate_failures, 1);
    assert_eq!(state.finalizations[0].outcome, ExecutionOutcome::Succeeded);
}

#[test]
fn recovered_credential_retries_the_same_account_exactly_once() {
    let operation = generate_operation();
    // 同账号凭据恢复不依赖换号预算
    let route_plan = plan_with_policy(
        &operation,
        AccountSelectionPolicy::new(RotationStrategy::Smart, NonZeroU32::MIN)
            .with_max_account_rotations(0),
    );
    let (coordinator, store, provider) = coordinator(vec![
        Script::Stream {
            account_id: "acct_first",
            items: vec![Err(ProviderError::new(
                ProviderErrorKind::Unauthorized,
                UpstreamSendState::Sent,
            )
            .with_status(401)
            .with_replay_safe()
            .with_same_account_retry())],
        },
        Script::Stream {
            account_id: "acct_first",
            items: complete_stream(None),
        },
    ]);

    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .expect("start execution");
    let (release, gate) = oneshot::channel();
    *store.intermediate_gate.lock().unwrap() = Some(gate);
    block_on(async {
        let mut collect = Box::pin(session.collect_uncommitted());
        assert!(futures::poll!(collect.as_mut()).is_pending());
        assert_eq!(provider.contexts.lock().unwrap().len(), 1);
        assert_eq!(provider.released_leases.load(Ordering::SeqCst), 1);
        release.send(()).unwrap();
        collect.await.expect("recovered account succeeds");
    });
    block_on(session.commit_downstream(Some(200))).expect("commit response");

    let contexts = provider.contexts.lock().expect("contexts lock");
    let account = ProviderAccountId::new("acct_first").expect("account");
    assert_eq!(contexts.len(), 2);
    assert_eq!(contexts[1].required_account(), Some(&account));
    assert!(!contexts[1].excluded_accounts().contains(&account));
    assert!(contexts[1].credential_recovery_attempted());
    let state = store.state.lock().expect("store lock");
    assert_eq!(state.attempts.len(), 2);
    assert_eq!(state.intermediate_failures, 1);
    assert_eq!(state.finalizations[0].outcome, ExecutionOutcome::Succeeded);
}

#[test]
fn retryable_error_after_credential_recovery_switches_account_instead_of_terminating() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let (coordinator, store, provider) = coordinator(vec![
        Script::Stream {
            account_id: "acct_first",
            items: vec![Err(ProviderError::new(
                ProviderErrorKind::Unauthorized,
                UpstreamSendState::Sent,
            )
            .with_status(401)
            .with_replay_safe()
            .with_same_account_retry())],
        },
        Script::Stream {
            account_id: "acct_first",
            items: vec![Err(ProviderError::new(
                ProviderErrorKind::RateLimited,
                UpstreamSendState::Sent,
            )
            .with_status(429)
            .with_replay_safe())],
        },
        Script::Stream {
            account_id: "acct_second",
            items: complete_stream(None),
        },
    ]);

    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .expect("start execution");
    block_on(session.collect_uncommitted()).expect("third attempt succeeds on another account");
    block_on(session.commit_downstream(Some(200))).expect("commit response");

    let contexts = provider.contexts.lock().expect("contexts lock");
    let first = ProviderAccountId::new("acct_first").expect("account");
    assert_eq!(contexts.len(), 3);
    assert_eq!(contexts[1].required_account(), Some(&first));
    assert!(contexts[1].credential_recovery_attempted());
    // recovery 钉账号只绑定 replay attempt；replay 上的 429 之后必须能换号
    assert_eq!(contexts[2].required_account(), None);
    assert!(contexts[2].excluded_accounts().contains(&first));
    let state = store.state.lock().expect("store lock");
    assert_eq!(state.attempts.len(), 3);
    assert_eq!(state.intermediate_failures, 2);
    assert_eq!(state.finalizations[0].outcome, ExecutionOutcome::Succeeded);
}

#[test]
fn explicit_429_rotates_accounts_before_output_even_after_an_uncommitted_start() {
    for started in [false, true] {
        let operation = generate_operation();
        let route_plan = plan(&operation);
        let mut items = Vec::new();
        if started {
            items.push(Ok(GatewayEvent::Started(ResponseMeta::new(
                "response-started",
                "gpt-5",
            ))));
        }
        items.push(Err(ProviderError::new(
            ProviderErrorKind::RateLimited,
            UpstreamSendState::Sent,
        )
        .with_status(429)
        .with_replay_safe()));
        let (coordinator, store, provider) = coordinator(vec![
            Script::Stream {
                account_id: "acct_first",
                items,
            },
            Script::Stream {
                account_id: "acct_second",
                items: complete_stream(None),
            },
        ]);

        let mut session = block_on(coordinator.start(
            model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
            operation,
            route_plan,
            None,
            None,
            CancellationToken::new(),
        ))
        .expect("start execution");
        block_on(session.collect_uncommitted()).expect("second account succeeds");
        block_on(session.commit_downstream(Some(200))).expect("commit response");

        let contexts = provider.contexts.lock().expect("contexts lock");
        assert_eq!(contexts.len(), 2, "started {started}");
        assert!(
            contexts[1]
                .excluded_accounts()
                .contains(&ProviderAccountId::new("acct_first").expect("account id"))
        );
        let state = store.state.lock().expect("store lock");
        assert_eq!(state.attempts.len(), 2);
        assert_eq!(state.intermediate_failures, 1);
        assert_eq!(state.finalizations[0].outcome, ExecutionOutcome::Succeeded);
    }
}

#[test]
fn rate_limited_account_exhaustion_survives_a_later_empty_selection() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let (coordinator, store, _) = coordinator(vec![
        Script::Stream {
            account_id: "acct_first",
            items: vec![Err(ProviderError::new(
                ProviderErrorKind::RateLimited,
                UpstreamSendState::Sent,
            )
            .with_source(std::io::Error::other("ORIGINAL_RATE_LIMIT_CAUSE"))
            .with_status(429)
            .with_upstream_code(OpaqueUpstreamValue::new("rate_limit_exceeded"))
            .with_retry_after(Duration::from_secs(30))
            .with_replay_safe())],
        },
        Script::Error(ProviderError::new(
            ProviderErrorKind::NoEligibleAccount,
            UpstreamSendState::NotSent,
        )),
    ]);

    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .expect("start execution");
    let error = block_on(session.collect_uncommitted())
        .expect_err("exhausted account must remain a rate-limit response");
    let gateway_core::engine::EngineError::Provider(error) = error else {
        panic!("expected provider error")
    };

    assert_eq!(error.kind(), ProviderErrorKind::RateLimited);
    assert_eq!(error.upstream_status(), Some(429));
    assert_eq!(
        error.upstream_code().map(OpaqueUpstreamValue::as_str),
        Some("rate_limit_exceeded")
    );
    assert_eq!(error.retry_after(), Some(Duration::from_secs(30)));
    let state = store.state.lock().expect("store lock");
    assert_eq!(state.created, 1);
    assert_eq!(state.attempts.len(), 1);
    assert_eq!(state.intermediate_failures, 1);
    assert_eq!(state.finalizations.len(), 1);
    // attempt-1 已把 sent 落库；attempt-2 空选路终态不得降级回 not_sent
    assert_eq!(state.finalizations[0].send_state, UpstreamSendState::Sent);
    assert_eq!(state.finalizations[0].upstream_status_code, Some(429));
    assert_eq!(
        state.finalizations[0].provider_error_code.as_deref(),
        Some("rate_limit_exceeded")
    );
    let details: Value =
        serde_json::from_str(state.finalizations[0].error_details.as_deref().unwrap()).unwrap();
    assert_eq!(
        details["causes"]["messages"],
        json!(["ORIGINAL_RATE_LIMIT_CAUSE"])
    );
}

#[test]
fn non_idempotent_sent_failure_without_provider_proof_is_not_retried() {
    let (store, provider) = terminal_non_idempotent_failure(
        vec![Err(ProviderError::new(
            ProviderErrorKind::RateLimited,
            UpstreamSendState::Sent,
        ))],
        None,
    );
    assert_eq!(provider.contexts.lock().expect("contexts lock").len(), 1);
    let state = store.state.lock().expect("store lock");
    assert_eq!(state.attempts.len(), 1);
    assert_eq!(state.intermediate_failures, 0);
}

#[test]
fn explicit_429_with_ambiguous_send_state_is_not_retried() {
    let (store, provider) = terminal_non_idempotent_failure(
        vec![Err(ProviderError::new(
            ProviderErrorKind::RateLimited,
            UpstreamSendState::Ambiguous,
        )
        .with_status(429)
        .with_replay_safe())],
        None,
    );
    assert_eq!(provider.contexts.lock().expect("contexts lock").len(), 1);
    let state = store.state.lock().expect("store lock");
    assert_eq!(
        state.finalizations[0].send_state,
        UpstreamSendState::Ambiguous
    );
    assert_eq!(state.intermediate_failures, 0);
}

#[test]
fn atomic_response_failed_should_rotate_account_before_stream_commit() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let mut failure = atomic_response_failed("response-first-failed", "first account failure");
    let mut events = failure.take_atomic_client_events();
    events[0].attach_observation(
        ProviderResponseObservation::new(UpstreamTransport::new("http_sse").unwrap())
            .with_request_id(OpaqueUpstreamValue::new("upstream-failed-attempt")),
    );
    let (coordinator, store, provider) = coordinator(vec![
        Script::ObservedStream {
            account_id: "acct_first",
            items: vec![Err(failure.with_atomic_client_events(events))],
        },
        Script::Stream {
            account_id: "acct_second",
            items: complete_stream(None),
        },
    ]);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .expect("start execution");

    let first = block_on(session.next_event())
        .expect("second account should produce the first delivery")
        .expect("started event");
    let delivered = first.into_provider_events();
    assert!(delivered.iter().flat_map(ProviderEvent::canonical_facts).any(
        |event| matches!(event, GatewayEvent::Started(meta) if meta.response_id() == "response-1")
    ));
    assert!(
        !delivered
            .iter()
            .filter_map(ProviderEvent::wire_event)
            .any(|wire| {
                wire.data().pointer("/response/id").and_then(Value::as_str)
                    == Some("response-first-failed")
            })
    );
    block_on(session.commit_downstream(Some(200))).expect("commit second account");
    while block_on(session.next_event())
        .expect("successful stream")
        .is_some()
    {}

    assert_eq!(provider.contexts.lock().expect("contexts lock").len(), 2);
    let state = store.state.lock().expect("store lock");
    assert_eq!(state.commits, 1);
    assert_eq!(state.intermediate_failures, 1);
    assert_eq!(
        state.intermediate_request_ids,
        [Some("upstream-failed-attempt".to_owned())]
    );
    assert_eq!(state.finalizations[0].outcome, ExecutionOutcome::Succeeded);
}

#[test]
fn bare_atomic_response_failed_should_rotate_before_the_first_delivery() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let (coordinator, store, provider) = coordinator(vec![
        Script::ObservedStream {
            account_id: "acct_first",
            items: vec![Err(bare_atomic_response_failed("response-bare-failed"))],
        },
        Script::Stream {
            account_id: "acct_second",
            items: complete_stream(None),
        },
    ]);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .expect("start execution");

    let first = block_on(session.next_event())
        .expect("second account should replace the bare failure")
        .expect("second account started event");
    assert!(first
        .into_provider_events()
        .iter()
        .flat_map(ProviderEvent::canonical_facts)
        .any(|event| matches!(event, GatewayEvent::Started(meta) if meta.response_id() == "response-1")));
    block_on(session.commit_downstream(Some(200))).expect("commit second account");
    while block_on(session.next_event())
        .expect("successful stream")
        .is_some()
    {}

    assert_eq!(provider.contexts.lock().expect("contexts lock").len(), 2);
    let state = store.state.lock().expect("store lock");
    assert_eq!(state.intermediate_failures, 1);
    assert_eq!(state.finalizations[0].outcome, ExecutionOutcome::Succeeded);
}

#[test]
fn exhausted_atomic_response_failed_should_deliver_only_the_last_failure_once() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let scripts = (1..=route_plan.max_attempts().get())
        .map(|attempt| {
            let response_id = format!("response-attempt-{attempt}-failed");
            let marker = if attempt == route_plan.max_attempts().get() {
                "last upstream failure".to_owned()
            } else {
                format!("discarded failure {attempt}")
            };
            Script::ObservedStream {
                account_id: "acct_failed",
                items: vec![Err(atomic_response_failed(&response_id, &marker))],
            }
        })
        .collect::<Vec<_>>();
    let expected_attempts = route_plan.max_attempts().get();
    let expected_last_response = format!("response-attempt-{expected_attempts}-failed");
    let (coordinator, store, provider) = coordinator(scripts);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .expect("start execution");

    let terminal = block_on(session.next_event())
        .expect("last failure remains deliverable")
        .expect("terminal failure batch");
    assert_eq!(
        terminal.commit_requirement(),
        CommitRequirement::CommitBeforeDelivery
    );
    let events = terminal.into_provider_events();
    let failures = events
        .iter()
        .filter_map(ProviderEvent::wire_event)
        .filter(|wire| wire.event_type() == Some("response.failed"))
        .collect::<Vec<_>>();
    assert_eq!(failures.len(), 1);
    assert_eq!(
        failures[0]
            .data()
            .pointer("/response/id")
            .and_then(Value::as_str),
        Some(expected_last_response.as_str())
    );
    assert!(
        failures[0]
            .data()
            .to_string()
            .contains("last upstream failure")
    );
    block_on(session.commit_downstream(Some(200))).expect("commit original terminal failure");
    let error = block_on(session.next_event()).expect_err("typed failure finalizes the request");
    assert!(matches!(error, EngineError::Provider(_)));
    assert!(session.is_finalized());

    assert_eq!(
        provider.contexts.lock().expect("contexts lock").len(),
        usize::try_from(expected_attempts).expect("attempt count fits usize")
    );
    let state = store.state.lock().expect("store lock");
    assert_eq!(
        state.intermediate_failures,
        usize::try_from(expected_attempts - 1).expect("attempt count fits usize")
    );
    assert_eq!(state.commits, 1);
    assert_eq!(state.finalizations[0].outcome, ExecutionOutcome::Incomplete);
    assert!(state.finalizations[0].committed);
}

#[test]
fn empty_selection_after_atomic_failure_should_deliver_the_last_upstream_wire() {
    for kind in [
        ProviderErrorKind::NoEligibleAccount,
        ProviderErrorKind::SessionPolicyRestricted,
    ] {
        let operation = generate_operation();
        let route_plan = plan(&operation);
        let mut failure = bare_atomic_response_failed("response-only-failed");
        let mut events = failure.take_atomic_client_events();
        events.push(ProviderEvent::canonical(GatewayEvent::ProviderCost(
            ProviderReportedCost::from_usd_ticks(500).unwrap(),
        )));
        let failure = failure.with_atomic_client_events(events);
        let (coordinator, store, provider) = coordinator(vec![
            Script::ObservedStream {
                account_id: "acct_only",
                items: vec![Err(failure)],
            },
            Script::Error(ProviderError::new(kind, UpstreamSendState::NotSent)),
        ]);
        let mut session = block_on(coordinator.start(
            model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
            operation,
            route_plan,
            None,
            None,
            CancellationToken::new(),
        ))
        .expect("start execution");

        let terminal = block_on(session.next_event())
            .expect("last account failure remains deliverable")
            .expect("terminal failure batch");
        let events = terminal.into_provider_events();
        let failure = events
            .iter()
            .filter_map(ProviderEvent::wire_event)
            .find(|wire| wire.event_type() == Some("response.failed"))
            .expect("last upstream response.failed");
        assert_eq!(
            failure
                .data()
                .pointer("/response/id")
                .and_then(Value::as_str),
            Some("response-only-failed")
        );
        block_on(session.commit_downstream(Some(200))).expect("commit terminal failure");
        assert!(matches!(
            block_on(session.next_event()),
            Err(EngineError::Provider(_))
        ));

        assert_eq!(provider.contexts.lock().expect("contexts lock").len(), 2);
        assert_eq!(
            session.budget_charge().amount_usd.scaled(),
            500,
            "restoring a discarded failure must not charge its usage twice"
        );
        let state = store.state.lock().expect("store lock");
        assert_eq!(state.attempts.len(), 1);
        assert_eq!(state.intermediate_failures, 1);
        assert_eq!(state.finalizations[0].outcome, ExecutionOutcome::Incomplete);
        assert_eq!(
            state.finalizations[0].client_response_id.as_deref(),
            Some("response-only-failed")
        );
        assert_eq!(
            state.finalizations[0].upstream_response_id.as_deref(),
            Some("response-only-failed")
        );
    }
}

#[test]
fn atomic_response_failed_keeps_collect_uncommitted_error_semantics() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let (coordinator, store, provider) = coordinator(vec![Script::ObservedStream {
        account_id: "acct_required",
        items: vec![Err(atomic_response_failed(
            "response-required-failed",
            "required account failure",
        ))],
    }]);
    let required = ProviderAccountId::new("acct_required").expect("required account");
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        Some(required),
        None,
        CancellationToken::new(),
    ))
    .expect("start execution");

    let error = block_on(session.collect_uncommitted())
        .expect_err("non-streaming collection must keep returning the typed failure");
    assert!(matches!(error, EngineError::Provider(_)));
    assert!(session.is_finalized());
    assert_eq!(provider.contexts.lock().expect("contexts lock").len(), 1);
    let state = store.state.lock().expect("store lock");
    assert_eq!(state.commits, 0);
    assert_eq!(state.intermediate_failures, 0);
    assert_eq!(state.finalizations[0].outcome, ExecutionOutcome::Failed);
}

#[test]
fn native_continuation_explicit_429_is_not_retried() {
    let continuation = NativeContinuationPin::new(
        PreviousResponseId::new("previous-secret-id"),
        PreviousResponseId::new("provider-native-id"),
        ClientApiKeyId::new("key_client_1").expect("client key"),
        ProviderKind::new("openai").expect("provider"),
        ProviderAccountId::new("acct_first").expect("account"),
    );
    let (store, provider) = terminal_non_idempotent_failure(
        vec![Err(ProviderError::new(
            ProviderErrorKind::RateLimited,
            UpstreamSendState::Sent,
        )
        .with_status(429)
        .with_replay_safe())],
        Some(ContinuationBinding::Pinned(continuation)),
    );
    assert_eq!(provider.contexts.lock().expect("contexts lock").len(), 1);
    let state = store.state.lock().expect("store lock");
    assert_eq!(state.attempts.len(), 1);
    assert_eq!(state.intermediate_failures, 0);
}

#[test]
fn external_continuation_explicit_429_is_not_retried() {
    let opaque_response_id = format!("resp_{}\0opaque", "x".repeat(257));
    let continuation = ContinuationBinding::External(PreviousResponseId::new(opaque_response_id));
    let (store, provider) = terminal_non_idempotent_failure(
        vec![Err(ProviderError::new(
            ProviderErrorKind::RateLimited,
            UpstreamSendState::Sent,
        )
        .with_status(429)
        .with_replay_safe())],
        Some(continuation),
    );
    assert_eq!(provider.contexts.lock().expect("contexts lock").len(), 1);
    assert!(
        provider.contexts.lock().expect("contexts lock")[0]
            .account_state_owner()
            .is_none()
    );
    let state = store.state.lock().expect("store lock");
    assert_eq!(state.attempts.len(), 1);
    assert_eq!(state.intermediate_failures, 0);
}

#[test]
fn ambiguous_send_state_stops_retry() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let (coordinator, store, provider) = coordinator(vec![
        Script::Stream {
            account_id: "acct_first",
            items: vec![Err(ProviderError::new(
                ProviderErrorKind::Transport,
                UpstreamSendState::Ambiguous,
            )
            .with_replay_safe())],
        },
        Script::Stream {
            account_id: "acct_second",
            items: complete_stream(None),
        },
    ]);

    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .expect("start execution");
    let error =
        block_on(session.collect_uncommitted()).expect_err("ambiguous send cannot be replayed");

    assert!(matches!(
        error,
        gateway_core::engine::EngineError::Provider(_)
    ));
    assert_eq!(provider.contexts.lock().expect("contexts lock").len(), 1);
    let state = store.state.lock().expect("store lock");
    assert_eq!(state.attempts.len(), 1);
    assert_eq!(state.intermediate_failures, 0);
    let finalization = &state.finalizations[0];
    assert_eq!(finalization.outcome, ExecutionOutcome::Failed);
    assert_eq!(finalization.send_state, UpstreamSendState::Ambiguous);
    assert_eq!(session.budget_charge().amount_usd.scaled(), 0);
    assert_eq!(finalization.attempt_count, 1);
    assert!(!finalization.committed);
    assert!(finalization.latency_ms.is_some());
}

#[test]
fn ambiguous_pre_delivery_retry_marker_does_not_rotate_account() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let checkpoint = ProviderSessionState::new(
        "openai",
        Map::from_iter([("checkpoint".to_owned(), json!("opaque-state"))]),
    )
    .expect("provider checkpoint");
    let mut checkpoint_event = ProviderEvent::observation(ProviderResponseObservation::new(
        UpstreamTransport::new("websocket").expect("transport"),
    ));
    checkpoint_event.attach_session_update(checkpoint);
    let (coordinator, store, provider) = coordinator(vec![
        Script::ObservedStream {
            account_id: "acct_first",
            items: vec![
                Ok(checkpoint_event),
                Err(
                    ProviderError::new(ProviderErrorKind::Transport, UpstreamSendState::Ambiguous)
                        .with_pre_delivery_retry(),
                ),
            ],
        },
        Script::Stream {
            account_id: "acct_second",
            items: complete_stream(None),
        },
    ]);

    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .expect("start execution");
    let error = block_on(session.collect_uncommitted())
        .expect_err("ambiguous payload state must suppress provider-requested replay");

    assert!(matches!(error, EngineError::Provider(_)));
    let contexts = provider.contexts.lock().expect("contexts lock");
    assert_eq!(contexts.len(), 1);
    let state = store.state.lock().expect("store lock");
    assert_eq!(state.intermediate_failures, 0);
    assert_eq!(state.finalizations[0].attempt_count, 1);
    assert_eq!(state.finalizations[0].outcome, ExecutionOutcome::Failed);
}

#[test]
fn ambiguous_transport_retry_keeps_the_account_without_claiming_replay_safety() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let checkpoint = ProviderSessionState::new(
        "openai",
        Map::from_iter([("checkpoint".to_owned(), json!("opaque-state"))]),
    )
    .expect("provider checkpoint");
    let mut checkpoint_event = ProviderEvent::observation(ProviderResponseObservation::new(
        UpstreamTransport::new("websocket").expect("transport"),
    ));
    checkpoint_event.attach_session_update(checkpoint);
    let retry_index = NonZeroU32::new(1).expect("retry index");
    let (coordinator, store, provider) = coordinator(vec![
        Script::ObservedStream {
            account_id: "acct_first",
            items: vec![
                Ok(checkpoint_event),
                Err(
                    ProviderError::new(ProviderErrorKind::Transport, UpstreamSendState::Ambiguous)
                        .with_pre_delivery_transport_retry(retry_index, Duration::ZERO),
                ),
            ],
        },
        Script::Stream {
            account_id: "acct_first",
            items: complete_stream(None),
        },
    ]);

    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .expect("start execution");
    block_on(session.collect_uncommitted()).expect("bounded transport recovery succeeds");
    block_on(session.commit_downstream(Some(200))).expect("commit winning response");
    let contexts = provider.contexts.lock().expect("contexts lock");
    assert_eq!(contexts.len(), 2);
    assert_eq!(
        contexts[1].transport(),
        AttemptTransport::Retry(retry_index)
    );
    assert_eq!(
        contexts[1].required_account(),
        Some(&ProviderAccountId::new("acct_first").unwrap())
    );
    assert!(contexts[1].excluded_accounts().is_empty());
    let state = store.state.lock().expect("store lock");
    assert_eq!(state.intermediate_failures, 1);
    assert_eq!(state.finalizations[0].attempt_count, 2);
    assert_eq!(state.finalizations[0].outcome, ExecutionOutcome::Succeeded);
    assert!(state.send_states.contains(&UpstreamSendState::Ambiguous));
    assert_eq!(state.finalizations[0].send_state, UpstreamSendState::Sent);
}

#[test]
fn pre_delivery_transport_fallback_retries_the_same_account_with_fallback_transport() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let (coordinator, store, provider) = coordinator(vec![
        Script::Stream {
            account_id: "acct_first",
            items: vec![Err(ProviderError::new(
                ProviderErrorKind::Transport,
                UpstreamSendState::NotSent,
            )
            .with_pre_delivery_transport_fallback())],
        },
        Script::Stream {
            account_id: "acct_first",
            items: complete_stream(None),
        },
    ]);

    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .expect("start execution");
    block_on(session.collect_uncommitted()).expect("same-account fallback succeeds");
    block_on(session.commit_downstream(Some(200))).expect("commit winning response");

    let original = ProviderAccountId::new("acct_first").expect("account id");
    let contexts = provider.contexts.lock().expect("contexts lock");
    assert_eq!(contexts.len(), 2);
    assert_eq!(contexts[0].transport(), AttemptTransport::Default);
    assert_eq!(contexts[1].transport(), AttemptTransport::Fallback);
    assert_eq!(contexts[1].required_account(), Some(&original));
    assert!(!contexts[1].excluded_accounts().contains(&original));
    let state = store.state.lock().expect("store lock");
    assert_eq!(state.intermediate_failures, 1);
    assert_eq!(state.finalizations[0].outcome, ExecutionOutcome::Succeeded);
}

#[test]
fn provider_owned_transport_retries_keep_the_same_account_until_fallback() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let retry_one = NonZeroU32::new(1).expect("non-zero retry index");
    let retry_two = NonZeroU32::new(2).expect("non-zero retry index");
    let transport_error =
        || ProviderError::new(ProviderErrorKind::Transport, UpstreamSendState::NotSent);
    let (coordinator, store, provider) = coordinator(vec![
        Script::Stream {
            account_id: "acct_first",
            items: vec![Err(
                transport_error().with_pre_delivery_transport_retry(retry_one, Duration::ZERO)
            )],
        },
        Script::Stream {
            account_id: "acct_first",
            items: vec![Err(
                transport_error().with_pre_delivery_transport_retry(retry_two, Duration::ZERO)
            )],
        },
        Script::Stream {
            account_id: "acct_first",
            items: vec![Err(transport_error().with_pre_delivery_transport_fallback())],
        },
        Script::Stream {
            account_id: "acct_first",
            items: complete_stream(None),
        },
    ]);

    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .expect("start execution");
    block_on(session.collect_uncommitted()).expect("fallback succeeds");
    block_on(session.commit_downstream(Some(200))).expect("commit winning response");

    let original = ProviderAccountId::new("acct_first").expect("account id");
    let contexts = provider.contexts.lock().expect("contexts lock");
    assert_eq!(contexts.len(), 4);
    assert_eq!(contexts[0].transport(), AttemptTransport::Default);
    assert_eq!(contexts[1].transport(), AttemptTransport::Retry(retry_one));
    assert_eq!(contexts[2].transport(), AttemptTransport::Retry(retry_two));
    assert_eq!(contexts[3].transport(), AttemptTransport::Fallback);
    for context in contexts.iter().skip(1) {
        assert_eq!(context.required_account(), Some(&original));
        assert!(!context.excluded_accounts().contains(&original));
    }
    let state = store.state.lock().expect("store lock");
    assert_eq!(state.intermediate_failures, 3);
    assert_eq!(state.finalizations[0].attempt_count, 4);
    assert_eq!(state.finalizations[0].outcome, ExecutionOutcome::Succeeded);
}

fn transient_rejection() -> ProviderError {
    ProviderError::new(
        ProviderErrorKind::UpstreamCapacityUnavailable,
        UpstreamSendState::Sent,
    )
    .with_replay_safe()
    .with_transient_retry_and_limit_policy(
        Duration::ZERO,
        Duration::ZERO,
        Duration::ZERO,
        TransientRetryPolicy::RetryThenRotateAccount,
        RetryAfterLimitPolicy::UseOverloadAction,
    )
}

#[test]
fn server_retry_advice_should_override_local_backoff_and_transport_fallback() {
    let advised_delay = Duration::from_millis(120);
    for rejection in [
        transient_rejection().with_transient_retry(
            Duration::from_millis(1),
            Duration::from_millis(1),
            Duration::from_secs(1),
            TransientRetryPolicy::RetryThenRotateAccount,
        ),
        transient_rejection().with_transient_retry(
            Duration::from_millis(1),
            Duration::from_millis(1),
            Duration::from_secs(1),
            TransientRetryPolicy::RetryThenReturnError,
        ),
        ProviderError::new(ProviderErrorKind::Transport, UpstreamSendState::NotSent)
            .with_pre_delivery_transport_fallback(),
    ] {
        let operation = generate_operation();
        let route_plan = plan(&operation);
        let (coordinator, _, provider) = coordinator(vec![
            Script::Stream {
                account_id: "acct_first",
                items: vec![Err(rejection.with_retry_after(advised_delay))],
            },
            Script::Stream {
                account_id: "acct_first",
                items: complete_stream(None),
            },
        ]);
        let mut session = block_on(coordinator.start(
            model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
            operation,
            route_plan,
            None,
            None,
            CancellationToken::new(),
        ))
        .unwrap();
        let started = std::time::Instant::now();
        let mut collection = Box::pin(session.collect_uncommitted());
        assert!(block_on(async { futures::poll!(&mut collection) }).is_pending());
        assert_eq!(provider.contexts.lock().unwrap().len(), 1);
        // 中断一次读取再恢复，仍需执行原退避并沿用原账号与传输策略
        drop(collection);
        block_on(session.collect_uncommitted()).unwrap();
        assert!(started.elapsed() >= advised_delay);
        let trace = session.trace().snapshot().unwrap();
        let retry = trace["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|event| event["stage"] == "retry.decided")
            .unwrap();
        assert_eq!(retry["data"]["delayMs"], 120);
        let contexts = provider.contexts.lock().unwrap();
        assert_eq!(contexts.len(), 2);
        assert_eq!(
            contexts[1].required_account(),
            Some(&ProviderAccountId::new("acct_first").unwrap())
        );
    }
}

fn transient_retry_plan(operation: &Operation, retries: u32) -> RoutingPlan {
    plan_with_settings(
        operation,
        AccountSelectionPolicy::new(RotationStrategy::Smart, NonZeroU32::MIN),
        Default::default(),
        FastMode::Default,
        BTreeMap::new(),
        |settings| settings.with_max_same_account_retries(retries),
    )
}

fn retry_after_plan(operation: &Operation, limit: u32) -> RoutingPlan {
    plan_with_settings(
        operation,
        AccountSelectionPolicy::new(RotationStrategy::Smart, NonZeroU32::MIN),
        Default::default(),
        FastMode::Default,
        BTreeMap::new(),
        |settings| settings.with_max_retry_after_seconds(limit),
    )
}

#[test]
fn native_overload_retry_spends_the_same_account_budget_on_the_exact_connection() {
    let Operation::Generate(generate) = generate_operation() else {
        unreachable!()
    };
    let operation = Operation::Generate(
        generate
            .with_provider_session_state(ProviderSessionState::new("openai", Map::new()).unwrap()),
    );
    let route_plan = plan_with_settings(
        &operation,
        AccountSelectionPolicy::new(RotationStrategy::Smart, NonZeroU32::MIN)
            .with_max_account_rotations(0),
        Default::default(),
        FastMode::Default,
        BTreeMap::new(),
        |settings| {
            settings
                .with_max_same_account_retries(1)
                .with_overload_retry(OverloadWaitAction::RetrySameAccount, vec![1, 2])
        },
    );
    let continuation = NativeContinuationPin::new(
        PreviousResponseId::new("client-previous"),
        PreviousResponseId::new("upstream-previous"),
        ClientApiKeyId::new("key_client_1").unwrap(),
        ProviderKind::new("openai").unwrap(),
        ProviderAccountId::new("acct_one").unwrap(),
    );
    let (coordinator, _, provider) = coordinator(
        [
            ContinuationRecoveryDisposition::RetryExactConnection,
            ContinuationRecoveryDisposition::ClientReplayRequired,
        ]
        .into_iter()
        .map(|disposition| Script::ObservedStream {
            account_id: "acct_one",
            items: vec![Err(transient_rejection()
                .with_retry_after(Duration::from_secs(350))
                .with_continuation_recovery_disposition(disposition))],
        })
        .collect(),
    );
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        Some(ContinuationBinding::Pinned(continuation)),
        CancellationToken::new(),
    ))
    .unwrap();
    let trace = session.trace();
    let Err(EngineError::Provider(error)) = block_on(session.collect_uncommitted()) else {
        panic!("expected the final overload");
    };
    assert_eq!(error.retry_after(), Some(Duration::from_secs(350)));
    let snapshot = trace.snapshot().unwrap();
    let decision = snapshot["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["stage"] == "retry.decided")
        .unwrap();
    assert_eq!(decision["data"]["delayMs"], 1000);
    let contexts = provider.contexts.lock().unwrap();
    assert_eq!(contexts.len(), 2);
    let rejected = |seconds| transient_rejection().with_retry_after(Duration::from_secs(seconds));
    assert!(contexts[0].continuation_backoff_enabled());
    assert!(!contexts[0].allows_continuation_backoff(&rejected(240)));
    assert!(contexts[0].allows_continuation_backoff(&rejected(241)));
    assert!(!contexts[1].continuation_backoff_enabled());
    assert!(!contexts[1].allows_continuation_backoff(&rejected(241)));
    assert_eq!(
        contexts[1].continuation_attempt(),
        ContinuationAttempt::Native
    );
    assert_eq!(contexts[1].required_account().unwrap().as_str(), "acct_one");
}

#[test]
fn successful_same_account_retry_does_not_forward_overload_headers_or_events() {
    let operation = generate_operation();
    let route_plan = plan_with_settings(
        &operation,
        AccountSelectionPolicy::new(RotationStrategy::Smart, NonZeroU32::MIN),
        Default::default(),
        FastMode::Default,
        BTreeMap::new(),
        |settings| settings.with_overload_retry(OverloadWaitAction::RetrySameAccount, vec![0]),
    );
    let observation = |headers| {
        ProviderEvent::observation(
            ProviderResponseObservation::new(UpstreamTransport::new("http_sse").unwrap())
                .with_client_headers(headers),
        )
    };
    let rejected = transient_rejection()
        .with_retry_after(Duration::from_secs(350))
        .with_atomic_client_events(vec![ProviderEvent::wire(
            ProtocolWireEvent::json("openai", Some("response.failed".to_owned()),
                json!({"type":"response.failed","response":{"error":{"headers":{"retry-after":"350"}}}})).unwrap(),
        )]);
    let mut success = vec![Ok(observation(vec![ProviderResponseHeader::new(
        "x-request-id",
        Bytes::from_static(b"success"),
    )]))];
    success.extend(
        complete_stream(None)
            .into_iter()
            .map(canonical_provider_event),
    );
    let (coordinator, _, provider) = coordinator(vec![
        Script::ObservedStream {
            account_id: "acct_first",
            items: vec![
                Ok(observation(vec![
                    ProviderResponseHeader::new("retry-after", Bytes::from_static(b"350")),
                    ProviderResponseHeader::new("retry-after-ms", Bytes::from_static(b"350000")),
                ])),
                Err(rejected),
            ],
        },
        Script::ObservedStream {
            account_id: "acct_first",
            items: success,
        },
    ]);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .unwrap();
    let events = block_on(session.collect_uncommitted()).unwrap();
    assert_eq!(provider.contexts.lock().unwrap().len(), 2);
    assert!(!events.is_empty());
    assert!(events.iter().all(|event| {
        event
            .wire_event()
            .is_none_or(|wire| wire.event_type() != Some("response.failed"))
    }));
    let headers = session.response_headers();
    assert_eq!(headers.len(), 1);
    assert_eq!(headers[0].name(), "x-request-id");
    assert_eq!(headers[0].value().as_ref(), b"success");
}

#[test]
fn overload_retry_uses_ordered_delays_and_keeps_the_original_advice_on_exhaustion() {
    let operation = generate_operation();
    let route_plan = plan_with_settings(
        &operation,
        AccountSelectionPolicy::new(RotationStrategy::Smart, NonZeroU32::MIN)
            .with_max_account_rotations(0),
        Default::default(),
        FastMode::Default,
        BTreeMap::new(),
        |settings| settings.with_overload_retry(OverloadWaitAction::RetrySameAccount, vec![1, 2]),
    );
    let advised = Duration::from_secs(350);
    let scripts = (0..4)
        .map(|_| Script::Stream {
            account_id: "acct_first",
            items: vec![Err(transient_rejection().with_retry_after(advised))],
        })
        .collect();
    let (coordinator, _, provider) = coordinator(scripts);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .unwrap();
    let trace = session.trace();
    let Err(EngineError::Provider(source)) = block_on(session.collect_uncommitted()) else {
        panic!("expected the terminal capacity rejection");
    };
    assert_eq!(source.retry_after(), Some(advised));
    let snapshot = trace.snapshot().unwrap();
    let delays: Vec<_> = snapshot["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["stage"] == "retry.decided")
        .map(|event| {
            assert_eq!(event["data"]["retryAfterExceeded"], true);
            event["data"]["delayMs"].as_u64()
        })
        .collect();
    assert_eq!(delays, [Some(1000), Some(2000), Some(2000), None]);
    let contexts = provider.contexts.lock().unwrap();
    assert_eq!(contexts.len(), 4);
    for context in &contexts[1..] {
        assert_eq!(context.required_account().unwrap().as_str(), "acct_first");
    }
}

#[test]
fn retry_after_at_or_below_the_configured_limit_keeps_the_full_wait() {
    for (limit, seconds) in [(240, 240), (60, 60), (400, 308)] {
        let operation = generate_operation();
        let route_plan = retry_after_plan(&operation, limit);
        let (coordinator, _, provider) = coordinator(vec![Script::Stream {
            account_id: "acct_first",
            items: vec![Err(
                transient_rejection().with_retry_after(Duration::from_secs(seconds))
            )],
        }]);
        let cancellation = CancellationToken::new();
        let mut session = block_on(coordinator.start(
            model_request(&operation, SystemTime::now() + Duration::from_secs(600)),
            operation,
            route_plan,
            None,
            None,
            cancellation.clone(),
        ))
        .unwrap();
        let trace = session.trace().clone();
        let mut collection = Box::pin(session.collect_uncommitted());
        assert!(block_on(async { futures::poll!(&mut collection) }).is_pending());
        let trace = trace.snapshot().unwrap();
        let retry = trace["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|event| event["stage"] == "retry.decided")
            .unwrap();
        assert_eq!(retry["data"]["delayMs"], seconds * 1000);
        assert_eq!(retry["data"]["retryAfterExceeded"], false);
        cancellation.cancel();
        assert!(matches!(block_on(collection), Err(EngineError::Cancelled)));
        assert_eq!(provider.contexts.lock().unwrap().len(), 1);
    }
}

#[test]
fn retry_after_above_the_configured_limit_rotates_without_waiting() {
    for (limit, seconds) in [(240, 241), (240, 308), (60, 61), (0, 1)] {
        for rejection in [
            transient_rejection(),
            ProviderError::new(ProviderErrorKind::Transport, UpstreamSendState::NotSent)
                .with_pre_delivery_transport_fallback(),
            ProviderError::new(ProviderErrorKind::Transport, UpstreamSendState::NotSent)
                .with_pre_delivery_transport_retry(NonZeroU32::MIN, Duration::from_secs(seconds)),
        ] {
            let operation = generate_operation();
            let route_plan = retry_after_plan(&operation, limit);
            let (coordinator, _, provider) = coordinator(vec![
                Script::Stream {
                    account_id: "acct_first",
                    items: vec![Err(rejection.with_retry_after(Duration::from_secs(seconds)))],
                },
                Script::Stream {
                    account_id: "acct_second",
                    items: complete_stream(None),
                },
            ]);
            let mut session = block_on(coordinator.start(
                model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
                operation,
                route_plan,
                None,
                None,
                CancellationToken::new(),
            ))
            .unwrap();
            let mut collection = Box::pin(session.collect_uncommitted());
            assert!(matches!(
                block_on(async { futures::poll!(&mut collection) }),
                std::task::Poll::Ready(Ok(_))
            ));
            drop(collection);
            let contexts = provider.contexts.lock().unwrap();
            assert_eq!(contexts.len(), 2);
            assert_eq!(contexts[1].required_account(), None);
            assert!(
                contexts[1]
                    .excluded_accounts()
                    .contains(&ProviderAccountId::new("acct_first").unwrap())
            );
        }
    }
}

#[test]
fn no_more_retry_skips_same_account_wait_even_when_retry_after_is_short() {
    let advised = Duration::from_secs(30);
    for (rejection, rotates) in [
        (
            transient_rejection()
                .with_same_account_retry_blocked()
                .with_retry_after(advised),
            true,
        ),
        (
            transient_rejection()
                .with_transient_retry(
                    Duration::ZERO,
                    Duration::ZERO,
                    Duration::ZERO,
                    TransientRetryPolicy::RetryThenReturnError,
                )
                .with_same_account_retry_blocked()
                .with_retry_after(advised),
            false,
        ),
    ] {
        let operation = generate_operation();
        let route_plan = retry_after_plan(&operation, 240);
        let mut scripts = vec![Script::Stream {
            account_id: "acct_first",
            items: vec![Err(rejection)],
        }];
        if rotates {
            scripts.push(Script::Stream {
                account_id: "acct_second",
                items: complete_stream(None),
            });
        }
        let (coordinator, _, provider) = coordinator(scripts);
        let mut session = block_on(coordinator.start(
            model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
            operation,
            route_plan,
            None,
            None,
            CancellationToken::new(),
        ))
        .unwrap();
        let trace = session.trace().clone();
        let mut collection = Box::pin(session.collect_uncommitted());
        let polled = block_on(async { futures::poll!(&mut collection) });
        let trace = trace.snapshot().unwrap();
        let retry = trace["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|event| event["stage"] == "retry.decided")
            .unwrap();
        assert_eq!(retry["data"]["sameAccountRetryBlocked"], true);
        assert_eq!(retry["data"]["transientRetry"], false);
        assert_eq!(retry["data"]["retryAfterExceeded"], false);
        if rotates {
            assert!(matches!(polled, std::task::Poll::Ready(Ok(_))));
            drop(collection);
            let contexts = provider.contexts.lock().unwrap();
            assert_eq!(contexts.len(), 2);
            assert_eq!(contexts[1].required_account(), None);
            assert!(
                contexts[1]
                    .excluded_accounts()
                    .contains(&ProviderAccountId::new("acct_first").unwrap())
            );
        } else {
            assert!(matches!(
                polled,
                std::task::Poll::Ready(Err(EngineError::Provider(error)))
                    if error.retry_after() == Some(advised)
            ));
            assert_eq!(provider.contexts.lock().unwrap().len(), 1);
        }
    }
}

#[test]
fn excessive_retry_after_preserves_the_error_when_rotation_is_unavailable_or_disallowed() {
    use OverloadWaitAction::{ReturnError, SwitchAccount};
    for (rejection, action, rotation_allowed) in [
        (transient_rejection(), SwitchAccount, true),
        (transient_rejection(), ReturnError, false),
        (
            transient_rejection().with_transient_retry(
                Duration::ZERO,
                Duration::ZERO,
                Duration::ZERO,
                TransientRetryPolicy::RetryThenReturnError,
            ),
            SwitchAccount,
            false,
        ),
        (
            ProviderError::new(ProviderErrorKind::Transport, UpstreamSendState::Ambiguous)
                .with_pre_delivery_transport_retry(NonZeroU32::MIN, Duration::from_secs(308)),
            SwitchAccount,
            false,
        ),
    ] {
        let operation = generate_operation();
        let route_plan = plan_with_settings(
            &operation,
            AccountSelectionPolicy::new(RotationStrategy::Smart, NonZeroU32::MIN)
                .with_max_account_rotations(1),
            Default::default(),
            FastMode::Default,
            BTreeMap::new(),
            |settings| settings.with_overload_retry(action, vec![0]),
        );
        let original = Bytes::from_static(
            br#"{"error":{"code":"server_is_overloaded","headers":{"retry-after":"308"}}}"#,
        );
        let expected_kind = rejection.kind();
        let rejection = rejection
            .with_retry_after(Duration::from_secs(308))
            .with_client_visible_upstream_response(ClientVisibleUpstreamResponse::new(
                503,
                Some(b"application/json".to_vec()),
                original.clone(),
            ));
        let mut scripts = vec![Script::Stream {
            account_id: "acct_first",
            items: vec![Err(rejection)],
        }];
        if rotation_allowed {
            scripts.push(Script::Error(ProviderError::new(
                ProviderErrorKind::NoEligibleAccount,
                UpstreamSendState::NotSent,
            )));
        }
        let (coordinator, _, provider) = coordinator(scripts);
        let mut session = block_on(coordinator.start(
            model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
            operation,
            route_plan,
            None,
            None,
            CancellationToken::new(),
        ))
        .unwrap();
        let mut collection = Box::pin(session.collect_uncommitted());
        let result = block_on(async { futures::poll!(&mut collection) });
        let std::task::Poll::Ready(Err(EngineError::Provider(error))) = result else {
            panic!("must return the original failure without waiting")
        };
        assert_eq!(error.kind(), expected_kind);
        assert_eq!(error.retry_after(), Some(Duration::from_secs(308)));
        assert_eq!(
            error.client_visible_upstream_response().unwrap().body(),
            &original
        );
        assert_eq!(
            provider.contexts.lock().unwrap().len(),
            if rotation_allowed { 2 } else { 1 }
        );
    }
}

#[test]
fn zero_server_retry_advice_should_override_nonzero_local_backoff() {
    for policy in [
        TransientRetryPolicy::RetryThenRotateAccount,
        TransientRetryPolicy::RetryThenReturnError,
    ] {
        let operation = generate_operation();
        let route_plan = retry_after_plan(&operation, 0);
        let (coordinator, _, _) = coordinator(vec![
            Script::Stream {
                account_id: "acct_first",
                items: vec![Err(transient_rejection()
                    .with_transient_retry(
                        Duration::from_secs(60),
                        Duration::from_secs(60),
                        Duration::from_secs(60),
                        policy,
                    )
                    .with_retry_after(Duration::ZERO))],
            },
            Script::Stream {
                account_id: "acct_first",
                items: complete_stream(None),
            },
        ]);
        let mut session = block_on(coordinator.start(
            model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
            operation,
            route_plan,
            None,
            None,
            CancellationToken::new(),
        ))
        .unwrap();
        let mut collection = Box::pin(session.collect_uncommitted());
        assert!(matches!(
            block_on(async { futures::poll!(&mut collection) }),
            std::task::Poll::Ready(Ok(_))
        ));
    }
}

#[test]
fn terminal_rejection_should_prevent_not_sent_rotation_and_explicit_transport_recovery() {
    for fallback in [false, true] {
        let operation = generate_operation();
        let route_plan = plan(&operation);
        let mut error =
            ProviderError::new(ProviderErrorKind::Unavailable, UpstreamSendState::NotSent)
                .with_replay_safe()
                .with_retry_prohibited();
        if fallback {
            error = error.with_pre_delivery_transport_fallback();
        }
        assert!(error.stable_snapshot().retry_is_prohibited());
        let (coordinator, store, provider) = coordinator(vec![Script::Stream {
            account_id: "acct_first",
            items: vec![Err(error)],
        }]);
        let mut session = block_on(coordinator.start(
            model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
            operation,
            route_plan,
            None,
            None,
            CancellationToken::new(),
        ))
        .unwrap();
        assert!(matches!(
            block_on(session.collect_uncommitted()),
            Err(EngineError::Provider(_))
        ));
        assert_eq!(provider.contexts.lock().unwrap().len(), 1);
        let state = store.state.lock().unwrap();
        let trace: Value = serde_json::from_str(
            state.finalizations[0]
                .diagnostic_trace_json
                .as_deref()
                .unwrap(),
        )
        .unwrap();
        let events = trace["events"].as_array().unwrap();
        let failed = events
            .iter()
            .find(|event| event["stage"] == "attempt.failed")
            .unwrap();
        assert_eq!(failed["data"]["recovery"]["retryProhibited"], true);
        let decision = events
            .iter()
            .find(|event| event["stage"] == "retry.decided")
            .unwrap();
        assert_eq!(decision["data"]["phase"], "execute");
        assert_eq!(decision["data"]["retryable"], false);
        assert_eq!(decision["data"]["retryProhibited"], true);
    }
}

#[test]
fn transient_retries_back_off_on_the_same_account_then_rotate_with_a_fresh_budget() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let mut scripts = (0..4)
        .map(|_| Script::Stream {
            account_id: "acct_first",
            items: vec![Err(transient_rejection())],
        })
        .collect::<Vec<_>>();
    scripts.push(Script::Stream {
        account_id: "acct_second",
        items: vec![Err(transient_rejection())],
    });
    scripts.push(Script::Stream {
        account_id: "acct_second",
        items: complete_stream(None),
    });
    let (coordinator, store, provider) = coordinator(scripts);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .expect("start execution");
    block_on(session.collect_uncommitted()).expect("second account succeeds");
    block_on(session.commit_downstream(Some(200))).expect("commit");
    let first = ProviderAccountId::new("acct_first").expect("account");
    let second = ProviderAccountId::new("acct_second").expect("account");
    let contexts = provider.contexts.lock().expect("contexts");
    assert_eq!(contexts.len(), 6);
    for context in &contexts[1..4] {
        assert_eq!(context.required_account(), Some(&first));
        assert!(!context.excluded_accounts().contains(&first));
    }
    assert_eq!(contexts[4].required_account(), None);
    assert!(contexts[4].excluded_accounts().contains(&first));
    assert_eq!(contexts[5].required_account(), Some(&second));
    assert!(!contexts[5].excluded_accounts().contains(&second));
    assert!(
        contexts
            .iter()
            .all(|context| context.transport() == AttemptTransport::Default)
    );
    assert_eq!(
        store.state.lock().expect("store").finalizations[0].attempt_count,
        6
    );
}

#[test]
fn transient_return_to_client_policy_keeps_the_account_and_preserves_the_final_error() {
    for succeeds in [false, true] {
        let operation = generate_operation();
        let route_plan = transient_retry_plan(&operation, 5);
        let jitter_millis = [3, 7, 2, 6, 4, 0];
        let failure = |attempt: usize| {
            ProviderError::new(ProviderErrorKind::Unavailable, UpstreamSendState::Sent)
                .with_status(503)
                .with_replay_safe()
                .with_client_visible_upstream_response(ClientVisibleUpstreamResponse::new(
                    503,
                    Some(b"application/json".to_vec()),
                    format!(
                        r#"{{"error":{{"code":"server_error","message":"attempt {attempt}"}}}}"#
                    )
                    .into(),
                ))
                .with_transient_retry(
                    Duration::from_millis(5),
                    Duration::from_millis(20),
                    Duration::from_millis(jitter_millis[attempt - 1]),
                    TransientRetryPolicy::RetryThenReturnError,
                )
        };
        let mut scripts = (1..=5)
            .map(|attempt| Script::Stream {
                account_id: "acct_first",
                items: vec![Err(failure(attempt))],
            })
            .collect::<Vec<_>>();
        scripts.push(Script::Stream {
            account_id: "acct_first",
            items: if succeeds {
                complete_stream(None)
            } else {
                vec![Err(failure(6))]
            },
        });
        scripts.push(Script::Stream {
            account_id: "acct_second",
            items: complete_stream(None),
        });
        let (coordinator, store, provider) = coordinator(scripts);
        let mut session = block_on(coordinator.start(
            model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
            operation,
            route_plan,
            None,
            None,
            CancellationToken::new(),
        ))
        .expect("start execution");
        let result = block_on(session.collect_uncommitted());
        if succeeds {
            result.expect("same account recovers");
            block_on(session.commit_downstream(Some(200))).expect("commit");
        } else {
            let Err(EngineError::Provider(error)) = result else {
                panic!("retry exhaustion must return the last failure without rotating");
            };
            assert_eq!(error.upstream_status(), Some(503));
            assert_eq!(
                error
                    .client_visible_upstream_response()
                    .unwrap()
                    .body()
                    .as_ref(),
                failure(6)
                    .client_visible_upstream_response()
                    .unwrap()
                    .body()
                    .as_ref(),
            );
        }
        let original = ProviderAccountId::new("acct_first").unwrap();
        let trace = session.trace().snapshot().unwrap();
        let delays: Vec<_> = trace["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|event| event["stage"] == "retry.decided")
            .filter_map(|event| event["data"]["delayMs"].as_u64())
            .collect();
        // 每次使用该次失败的抖动，指数基准封顶后再相加，不放大或截断抖动
        assert_eq!(delays, [8, 17, 22, 26, 24]);
        let contexts = provider.contexts.lock().unwrap();
        assert_eq!(contexts.len(), 6);
        for context in &contexts[1..] {
            assert_eq!(context.required_account(), Some(&original));
            assert!(!context.excluded_accounts().contains(&original));
        }
        let state = store.state.lock().unwrap();
        assert_eq!(state.intermediate_failures, 5);
        assert_eq!(state.finalizations[0].attempt_count, 6);
        assert_eq!(
            state.finalizations[0].outcome,
            if succeeds {
                ExecutionOutcome::Succeeded
            } else {
                ExecutionOutcome::Failed
            }
        );
    }
}

#[test]
fn transient_retries_consume_the_total_routing_budget() {
    let operation = generate_operation();
    let route_plan = transient_retry_plan(&operation, 31);
    let max_attempts = route_plan.max_attempts();
    let scripts = (0..max_attempts.get())
        .map(|_| Script::Stream {
            account_id: "acct_first",
            items: vec![Err(transient_rejection().with_transient_retry(
                Duration::ZERO,
                Duration::ZERO,
                Duration::ZERO,
                TransientRetryPolicy::RetryThenRotateAccount,
            ))],
        })
        .collect();
    let (coordinator, store, provider) = coordinator(scripts);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .expect("start execution");
    assert!(matches!(
        block_on(session.collect_uncommitted()),
        Err(EngineError::Provider(_))
    ));
    assert_eq!(
        provider.contexts.lock().expect("contexts").len(),
        max_attempts.get() as usize
    );
    assert_eq!(
        store.state.lock().expect("store").finalizations[0].attempt_count,
        max_attempts.get()
    );
}

#[test]
fn transient_retry_intent_does_not_supply_replay_proof_or_override_ambiguous_send() {
    for (send_state, prove_safe) in [
        (UpstreamSendState::Sent, false),
        (UpstreamSendState::Ambiguous, true),
    ] {
        let operation = generate_operation();
        let route_plan = plan(&operation);
        let mut error = ProviderError::new(ProviderErrorKind::Unavailable, send_state)
            .with_transient_retry(
                Duration::ZERO,
                Duration::ZERO,
                Duration::ZERO,
                TransientRetryPolicy::RetryThenRotateAccount,
            );
        if prove_safe {
            error = error.with_replay_safe();
        }
        let (coordinator, _, provider) = coordinator(vec![Script::Stream {
            account_id: "acct_first",
            items: vec![Err(error)],
        }]);
        let mut session = block_on(coordinator.start(
            model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
            operation,
            route_plan,
            None,
            None,
            CancellationToken::new(),
        ))
        .expect("start execution");
        assert!(matches!(
            block_on(session.collect_uncommitted()),
            Err(EngineError::Provider(_))
        ));
        assert_eq!(provider.contexts.lock().expect("contexts").len(), 1);
    }
}

#[test]
fn transient_backoff_obeys_request_deadline() {
    for policy in [
        TransientRetryPolicy::RetryThenRotateAccount,
        TransientRetryPolicy::RetryThenReturnError,
    ] {
        let operation = generate_operation();
        let route_plan = plan(&operation);
        let (coordinator, _, provider) = coordinator(vec![Script::Stream {
            account_id: "acct_first",
            items: vec![Err(transient_rejection().with_transient_retry(
                Duration::from_secs(60),
                Duration::from_secs(60),
                Duration::ZERO,
                policy,
            ))],
        }]);
        let mut session = block_on(coordinator.start(
            model_request(&operation, SystemTime::now() + Duration::from_millis(100)),
            operation,
            route_plan,
            None,
            None,
            CancellationToken::new(),
        ))
        .expect("start execution");
        assert!(matches!(
            block_on(session.collect_uncommitted()),
            Err(EngineError::Deadline)
        ));
        assert_eq!(provider.contexts.lock().expect("contexts").len(), 1);
    }
}

#[test]
fn interrupted_retry_preparation_keeps_the_required_account_and_transport() {
    for (error, transport) in [
        (
            ProviderError::new(ProviderErrorKind::Unauthorized, UpstreamSendState::Sent)
                .with_status(401)
                .with_replay_safe()
                .with_same_account_retry(),
            AttemptTransport::Default,
        ),
        (
            ProviderError::new(ProviderErrorKind::Transport, UpstreamSendState::NotSent)
                .with_pre_delivery_transport_fallback(),
            AttemptTransport::Fallback,
        ),
    ] {
        let operation = generate_operation();
        let route_plan = plan(&operation);
        let (coordinator, store, provider) = coordinator(vec![
            Script::Stream {
                account_id: "acct_first",
                items: vec![Err(error)],
            },
            Script::Pending,
            Script::Stream {
                account_id: "acct_first",
                items: complete_stream(None),
            },
        ]);
        let mut session = block_on(coordinator.start(
            model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
            operation,
            route_plan,
            None,
            None,
            CancellationToken::new(),
        ))
        .unwrap();
        let mut next = Box::pin(session.next_event());
        assert!(block_on(async { futures::poll!(&mut next) }).is_pending());
        assert_eq!(provider.contexts.lock().unwrap().len(), 2);
        drop(next);
        block_on(session.next_event()).unwrap().unwrap();
        let contexts = provider.contexts.lock().unwrap();
        let account = ProviderAccountId::new("acct_first").unwrap();
        assert_eq!(contexts[2].required_account(), Some(&account));
        assert_eq!(contexts[2].transport(), transport);
        assert_eq!(store.state.lock().unwrap().attempts.len(), 2);
    }
}

#[test]
fn transient_retry_keeps_http_fallback_for_the_pinned_account() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let (coordinator, _, provider) = coordinator(vec![
        Script::Stream {
            account_id: "acct_first",
            items: vec![Err(ProviderError::new(
                ProviderErrorKind::Transport,
                UpstreamSendState::NotSent,
            )
            .with_pre_delivery_transport_fallback())],
        },
        Script::Stream {
            account_id: "acct_first",
            items: vec![Err(transient_rejection())],
        },
        Script::Stream {
            account_id: "acct_first",
            items: complete_stream(None),
        },
    ]);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .expect("start execution");
    block_on(session.collect_uncommitted()).expect("fallback succeeds after backoff");
    let contexts = provider.contexts.lock().expect("contexts");
    assert_eq!(contexts.len(), 3);
    assert_eq!(contexts[2].transport(), AttemptTransport::Fallback);
}

#[test]
fn transient_retry_is_suppressed_for_required_accounts_and_committed_output() {
    for committed in [false, true] {
        let operation = generate_operation();
        let route_plan = plan(&operation);
        let mut items = Vec::new();
        if committed {
            items.push(Ok(GatewayEvent::Started(ResponseMeta::new(
                "response-visible",
                "gpt-5",
            ))));
        }
        items.push(Err(transient_rejection()));
        let (coordinator, _, provider) = coordinator(vec![Script::Stream {
            account_id: "acct_first",
            items,
        }]);
        let mut session = block_on(coordinator.start(
            model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
            operation,
            route_plan,
            (!committed).then(|| ProviderAccountId::new("acct_first").expect("account")),
            None,
            CancellationToken::new(),
        ))
        .expect("start execution");
        if committed {
            block_on(session.next_event())
                .expect("first event")
                .expect("visible event");
            block_on(session.commit_downstream(Some(200))).expect("commit output");
        }
        assert!(matches!(
            block_on(session.next_event()),
            Err(EngineError::Provider(_))
        ));
        assert_eq!(provider.contexts.lock().expect("contexts").len(), 1);
    }
}

#[test]
fn transient_backoff_can_be_cancelled_before_the_next_attempt() {
    for policy in [
        TransientRetryPolicy::RetryThenRotateAccount,
        TransientRetryPolicy::RetryThenReturnError,
    ] {
        let operation = generate_operation();
        let route_plan = plan(&operation);
        let (coordinator, _, provider) = coordinator(vec![Script::Stream {
            account_id: "acct_first",
            items: vec![Err(transient_rejection().with_transient_retry(
                Duration::from_secs(60),
                Duration::from_secs(60),
                Duration::ZERO,
                policy,
            ))],
        }]);
        let cancellation = CancellationToken::new();
        let mut session = block_on(coordinator.start(
            model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
            operation,
            route_plan,
            None,
            None,
            cancellation.clone(),
        ))
        .expect("start execution");
        let mut collection = Box::pin(session.collect_uncommitted());
        assert!(block_on(async { futures::poll!(&mut collection) }).is_pending());
        cancellation.cancel();
        assert!(matches!(block_on(collection), Err(EngineError::Cancelled)));
        assert_eq!(provider.contexts.lock().expect("contexts").len(), 1);
    }
}

#[test]
fn final_selection_exhaustion_returns_the_last_retryable_upstream_failure() {
    for selection_kind in [
        ProviderErrorKind::SessionPolicyRestricted,
        ProviderErrorKind::NoEligibleAccount,
        ProviderErrorKind::AccountCapacityUnavailable,
        ProviderErrorKind::QuotaExhausted,
        ProviderErrorKind::ConcurrencyQueueFull,
        ProviderErrorKind::ConcurrencyQueueTimeout,
    ] {
        let operation = generate_operation();
        let route_plan = plan(&operation);
        let raw_body = Bytes::from_static(b"{\"error\":\"last upstream body\"}\x00");
        let upstream_error =
            ProviderError::new(ProviderErrorKind::Transport, UpstreamSendState::NotSent)
                .with_pre_delivery_retry()
                .with_client_visible_upstream_error(ClientVisibleUpstreamError::new(
                    "message too big",
                    Some("1009".to_owned()),
                    Some("websocket_close_error".to_owned()),
                ))
                .with_client_visible_upstream_response(ClientVisibleUpstreamResponse::new(
                    502,
                    Some(b"application/json".to_vec()),
                    raw_body.clone(),
                ));
        let selection_error = ProviderError::new(selection_kind, UpstreamSendState::NotSent);
        let selection_error = if selection_kind == ProviderErrorKind::SessionPolicyRestricted {
            selection_error.with_retry_prohibited()
        } else {
            selection_error
        };
        let (coordinator, store, provider) = coordinator(vec![
            Script::Stream {
                account_id: "acct_first",
                items: vec![Err(upstream_error)],
            },
            Script::Error(selection_error),
        ]);

        let mut session = block_on(coordinator.start(
            model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
            operation,
            route_plan,
            None,
            None,
            CancellationToken::new(),
        ))
        .expect("start execution");
        let error = block_on(session.collect_uncommitted())
            .expect_err("empty selection must return the retained upstream failure");
        let EngineError::Provider(error) = error else {
            panic!("expected retained provider error");
        };

        assert_eq!(error.kind(), ProviderErrorKind::Transport);
        let detail = error
            .client_visible_upstream_error()
            .expect("structured upstream detail");
        assert_eq!(detail.message(), "message too big");
        assert_eq!(detail.code(), Some("1009"));
        assert_eq!(detail.error_type(), Some("websocket_close_error"));
        let response = error
            .client_visible_upstream_response()
            .expect("original upstream response");
        assert_eq!(response.status(), 502);
        assert_eq!(response.body(), &raw_body);

        assert_eq!(provider.contexts.lock().expect("contexts lock").len(), 2);
        let state = store.state.lock().expect("store lock");
        assert_eq!(state.intermediate_failures, 1);
        assert_eq!(state.finalizations[0].outcome, ExecutionOutcome::Failed);
        assert_eq!(
            state.finalizations[0].send_state,
            UpstreamSendState::NotSent
        );
    }
}

#[test]
fn new_terminal_failure_does_not_restore_the_last_upstream_failure() {
    for kind in [
        ProviderErrorKind::ProviderInfrastructureUnavailable,
        ProviderErrorKind::InvalidRequest,
        ProviderErrorKind::RequestPolicyDenied,
        ProviderErrorKind::Unavailable,
        ProviderErrorKind::Timeout,
    ] {
        let operation = generate_operation();
        let route_plan = plan(&operation);
        let upstream_error =
            ProviderError::new(ProviderErrorKind::Transport, UpstreamSendState::NotSent)
                .with_pre_delivery_retry()
                .with_client_visible_upstream_error(ClientVisibleUpstreamError::new(
                    "upstream marker",
                    Some("upstream_marker".to_owned()),
                    Some("upstream_error".to_owned()),
                ))
                .with_client_visible_upstream_response(ClientVisibleUpstreamResponse::new(
                    502,
                    Some(b"application/json".to_vec()),
                    Bytes::from_static(b"{\"error\":\"upstream marker\"}"),
                ));
        let (coordinator, store, provider) = coordinator(vec![
            Script::Stream {
                account_id: "acct_first",
                items: vec![Err(upstream_error)],
            },
            Script::Error(ProviderError::new(kind, UpstreamSendState::NotSent)),
        ]);

        let mut session = block_on(coordinator.start(
            model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
            operation,
            route_plan,
            None,
            None,
            CancellationToken::new(),
        ))
        .expect("start execution");
        let error = block_on(session.collect_uncommitted())
            .expect_err("new terminal failure must not be replaced by an earlier upstream error");
        let EngineError::Provider(error) = error else {
            panic!("expected provider error");
        };

        assert_eq!(error.kind(), kind);
        assert!(error.client_visible_upstream_error().is_none());
        assert!(error.client_visible_upstream_response().is_none());
        assert_eq!(provider.contexts.lock().expect("contexts lock").len(), 2);
        let state = store.state.lock().expect("store lock");
        assert_eq!(state.intermediate_failures, 1);
        assert_eq!(state.finalizations[0].outcome, ExecutionOutcome::Failed);
    }
}

#[test]
fn pre_delivery_retry_marker_is_ignored_after_downstream_commit() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let (coordinator, store, provider) = coordinator(vec![
        Script::Stream {
            account_id: "acct_first",
            items: vec![
                Ok(GatewayEvent::Started(ResponseMeta::new(
                    "response-visible",
                    "gpt-5",
                ))),
                Err(
                    ProviderError::new(ProviderErrorKind::Transport, UpstreamSendState::Ambiguous)
                        .with_pre_delivery_transport_fallback(),
                ),
            ],
        },
        Script::Stream {
            account_id: "acct_second",
            items: complete_stream(None),
        },
    ]);

    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .expect("start execution");
    let first = block_on(session.next_event())
        .expect("first event")
        .expect("visible event");
    assert_eq!(
        first.commit_requirement(),
        CommitRequirement::CommitBeforeDelivery
    );
    block_on(session.commit_downstream(Some(200))).expect("commit first event");
    let error = block_on(session.next_event()).expect_err("committed output cannot be replayed");

    assert!(matches!(error, EngineError::Provider(_)));
    assert_eq!(provider.contexts.lock().expect("contexts lock").len(), 1);
    let state = store.state.lock().expect("store lock");
    assert_eq!(state.intermediate_failures, 0);
    assert_eq!(state.finalizations[0].outcome, ExecutionOutcome::Incomplete);
    assert!(state.finalizations[0].committed);
}

#[test]
fn committed_start_prevents_replay_even_when_the_provider_marks_it_safe() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let (coordinator, store, provider) = coordinator(vec![
        Script::Stream {
            account_id: "acct_first",
            items: vec![
                Ok(GatewayEvent::Started(ResponseMeta::new(
                    "response-1",
                    "gpt-5",
                ))),
                Err(
                    ProviderError::new(ProviderErrorKind::Transport, UpstreamSendState::Sent)
                        .with_replay_safe(),
                ),
            ],
        },
        Script::Stream {
            account_id: "acct_second",
            items: complete_stream(None),
        },
    ]);

    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .expect("start execution");
    let first = block_on(session.next_event())
        .expect("first event")
        .expect("started event");
    assert_eq!(
        first.commit_requirement(),
        CommitRequirement::CommitBeforeDelivery
    );
    assert_eq!(first.into_provider_events().len(), 1);
    block_on(session.commit_downstream(Some(200))).expect("commit first event");
    block_on(session.next_event()).expect_err("committed stream failure must not be replayed");
    assert_eq!(provider.contexts.lock().expect("contexts lock").len(), 1);
    let state = store.state.lock().expect("store lock");
    assert_eq!(state.commits, 1);
    assert_eq!(state.intermediate_failures, 0);
    assert_eq!(state.finalizations[0].outcome, ExecutionOutcome::Incomplete);
    assert!(state.finalizations[0].committed);
    assert_eq!(state.finalizations[0].client_status_code, Some(200));
}

#[test]
fn discarded_first_batch_keeps_its_cost_but_does_not_commit_output() {
    let operation = generate_operation();
    let (coordinator, store, provider) = coordinator(vec![
        Script::Stream {
            account_id: "acct_first",
            items: vec![
                Ok(GatewayEvent::Started(ResponseMeta::new(
                    "discarded",
                    "gpt-5",
                ))),
                Ok(GatewayEvent::ProviderCost(
                    ProviderReportedCost::from_usd_ticks(23).unwrap(),
                )),
                Err(
                    ProviderError::new(ProviderErrorKind::Transport, UpstreamSendState::Sent)
                        .with_replay_safe(),
                ),
            ],
        },
        Script::Stream {
            account_id: "acct_second",
            items: complete_stream(None),
        },
    ]);
    let mut session = retry_session(&coordinator, "req_discard", operation, "key_client_1");
    let transport = session.response_commit();
    transport.record(Some(200));
    for _ in 0..2 {
        let event = block_on(session.next_event()).unwrap().unwrap();
        assert_eq!(
            event.commit_requirement(),
            CommitRequirement::CommitBeforeDelivery
        );
        session.discard_pending_delivery().unwrap();
    }
    let event = block_on(session.next_event()).unwrap().unwrap();
    assert_eq!(
        event.commit_requirement(),
        CommitRequirement::CommitBeforeDelivery
    );
    block_on(session.commit_downstream(Some(200))).unwrap();
    assert!(session.discard_pending_delivery().is_err());
    let last = block_on(session.next_event()).unwrap().unwrap();
    assert_eq!(
        last.commit_requirement(),
        CommitRequirement::AlreadyCommitted
    );
    assert!(block_on(session.next_event()).unwrap().is_none());
    assert_eq!(session.budget_charge().amount_usd.scaled(), 23);
    let contexts = provider.contexts.lock().unwrap();
    assert_eq!(contexts.len(), 2);
    assert!(
        contexts[1]
            .excluded_accounts()
            .contains(&ProviderAccountId::new("acct_first").unwrap())
    );
    let state = store.state.lock().unwrap();
    assert_eq!(state.commits, 1);
    assert_eq!(
        state.finalizations[0].client_response_id.as_deref(),
        Some("response-1")
    );
    assert_eq!(state.finalizations[0].cost_source, CostSource::Unavailable);
}

#[test]
fn delivered_prelude_allows_retry_without_control_until_non_replayable_delivery() {
    for (output, excessive_retry_after) in [
        (None, false),
        (Some("response.future"), false),
        (Some("response.output_text.delta"), false),
        (None, true),
        (Some("response.future"), true),
    ] {
        let operation = generate_operation();
        let route_plan = plan(&operation);
        let prelude = || {
            ProviderEvent::wire(
                ProtocolWireEvent::json(
                    "openai",
                    Some("response.created".to_owned()),
                    json!({"type":"response.created","response":{"id":"response-1","output":[]}}),
                )
                .unwrap(),
            )
            .with_replayable_prelude()
        };
        let mut items = vec![Ok(prelude())];
        let close_window = output.is_some();
        if let Some(event_type) = output {
            let mut data = json!({"type":event_type});
            if event_type == "response.output_text.delta" {
                data["delta"] = json!("hello");
            }
            items.push(Ok(ProviderEvent::wire(
                ProtocolWireEvent::json("openai", Some(event_type.to_owned()), data).unwrap(),
            )));
            // 后续前导不能撤销已交付的正文或未知事件
            items.push(Ok(prelude()));
        }
        items.push(Err(if excessive_retry_after {
            transient_rejection().with_retry_after(Duration::from_secs(308))
        } else {
            ProviderError::new(ProviderErrorKind::Transport, UpstreamSendState::Sent)
                .with_replay_safe()
        }));
        let (coordinator, store, provider) = coordinator(vec![
            Script::ObservedStream {
                account_id: "acct_first",
                items,
            },
            Script::Stream {
                account_id: "acct_second",
                items: complete_stream(None),
            },
        ]);
        let mut session = block_on(coordinator.start(
            model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
            operation,
            route_plan,
            None,
            None,
            CancellationToken::new(),
        ))
        .unwrap();
        let first = block_on(session.next_event()).unwrap().unwrap();
        assert!(first.into_provider_events()[0].is_replayable_prelude());
        block_on(session.commit_downstream(Some(200))).unwrap();
        if let Some(event_type) = output {
            let event = block_on(session.next_event()).unwrap().unwrap();
            assert_eq!(
                event.commit_requirement(),
                CommitRequirement::AlreadyCommitted
            );
            assert_eq!(
                event.into_provider_events()[0]
                    .wire_event()
                    .unwrap()
                    .event_type(),
                Some(event_type)
            );
        }
        let result = loop {
            match block_on(session.next_event()) {
                Ok(Some(_)) => {}
                terminal => break terminal,
            }
        };
        assert_eq!(result.is_err(), close_window);
        let attempts = if close_window { 1 } else { 2 };
        assert_eq!(provider.contexts.lock().unwrap().len(), attempts);
        let state = store.state.lock().unwrap();
        assert_eq!(state.commits, 1);
        assert_eq!(state.intermediate_failures, attempts - 1);
        assert_eq!(
            state.finalizations[0].outcome,
            if close_window {
                ExecutionOutcome::Incomplete
            } else {
                ExecutionOutcome::Succeeded
            }
        );
    }
}

#[test]
fn cancellation_before_pending_delivery_commit_reaches_terminal_state() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let (coordinator, store, provider) = coordinator(vec![Script::Stream {
        account_id: "acct_first",
        items: complete_stream(None),
    }]);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .expect("start execution");
    let first = block_on(session.next_event())
        .expect("first event")
        .expect("started event");
    assert_eq!(
        first.commit_requirement(),
        CommitRequirement::CommitBeforeDelivery
    );

    let (release, gate) = oneshot::channel();
    *store.send_gate.lock().unwrap() = Some(gate);
    block_on(async {
        let mut cancel = Box::pin(session.cancel_and_finalize());
        assert!(futures::poll!(cancel.as_mut()).is_pending());
        assert_eq!(provider.released_leases.load(Ordering::SeqCst), 1);
        release.send(()).unwrap();
        cancel.await.expect("cancel finalization");
    });

    assert!(session.is_finalized());
    let state = store.state.lock().expect("store lock");
    assert_eq!(state.commits, 0);
    assert_eq!(state.finalizations[0].outcome, ExecutionOutcome::Cancelled);
    assert_eq!(
        state.finalizations[0].provider,
        Some(builtin_identity("openai", "generate"))
    );
    assert!(!state.finalizations[0].committed);
    assert_eq!(session.budget_charge().amount_usd.scaled(), 0);
}

#[test]
fn no_eligible_account_before_stream_records_failure_without_fabricating_an_attempt() {
    for (kind, status, gateway_kind) in [
        (
            ProviderErrorKind::SessionPolicyRestricted,
            400,
            GatewayErrorKind::InvalidRequest,
        ),
        (
            ProviderErrorKind::NoEligibleAccount,
            503,
            GatewayErrorKind::NoAvailableProvider,
        ),
        (
            ProviderErrorKind::AccountPoolQuotaExhausted,
            429,
            GatewayErrorKind::AccountPoolQuotaExhausted,
        ),
    ] {
        let operation = generate_operation();
        let route_plan = plan(&operation);
        let (coordinator, store, _) = coordinator(vec![Script::Error(ProviderError::new(
            kind,
            UpstreamSendState::NotSent,
        ))]);

        let mut session = block_on(coordinator.start(
            model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
            operation,
            route_plan,
            None,
            None,
            CancellationToken::new(),
        ))
        .expect("start execution");
        let error = block_on(session.collect_uncommitted())
            .expect_err("provider failed before returning metadata");

        assert!(matches!(
            error,
            gateway_core::engine::EngineError::Provider(ref error)
                if error.kind() == kind
        ));
        assert!(session.is_finalized());
        block_on(session.record_client_status(status)).expect("HTTP error status");
        block_on(session.cancel_and_finalize()).expect("repeated finalization");
        let state = store.state.lock().expect("store lock");
        assert_eq!(state.created, 1);
        assert!(state.attempts.is_empty());
        assert_eq!(state.finalizations.len(), 1);
        assert_eq!(state.recorded_statuses, [status]);
        let finalization = &state.finalizations[0];
        assert_eq!(
            finalization.provider,
            Some(builtin_identity("openai", "generate"))
        );
        assert_eq!(finalization.outcome, ExecutionOutcome::Failed);
        assert_eq!(finalization.attempt_count, 0);
        assert_eq!(finalization.send_state, UpstreamSendState::NotSent);
        assert_eq!(finalization.error_kind, Some(gateway_kind));
        assert!(finalization.provider_account_ref.is_none());
        assert!(finalization.upstream_model_id.is_none());
        assert_eq!(finalization.upstream_transport, None);
        assert_eq!(finalization.total_tokens, None);
        assert_eq!(finalization.cost_ticks, None);
        assert_eq!(session.budget_charge().amount_usd.scaled(), 0);
        let trace: Value =
            serde_json::from_str(finalization.diagnostic_trace_json.as_deref().unwrap()).unwrap();
        let events = trace["events"].as_array().unwrap();
        assert!(
            events
                .iter()
                .any(|event| event["stage"] == "attempt.failed")
        );
        let decision = events
            .iter()
            .find(|event| event["stage"] == "retry.decided")
            .unwrap();
        assert_eq!(decision["data"]["phase"], "prepare");
        assert_eq!(decision["data"]["retryable"], false);
        assert_eq!(decision["data"]["requestSendState"], "not_sent");
        assert_eq!(events.last().unwrap()["stage"], "request.finished");
    }
}

#[test]
fn expired_deadline_finalizes_without_calling_provider() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let (coordinator, store, provider) = coordinator(vec![]);
    let deadline = SystemTime::now() - Duration::from_secs(1);
    let mut request = model_request(&operation, deadline);
    request.started_at = deadline - Duration::from_secs(30);

    let error = match block_on(coordinator.start(
        request,
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    )) {
        Ok(_) => panic!("deadline already elapsed"),
        Err(error) => error,
    };

    assert!(matches!(error, gateway_core::engine::EngineError::Deadline));
    assert!(provider.contexts.lock().expect("contexts lock").is_empty());
    let state = store.state.lock().expect("store lock");
    assert_eq!(state.created, 1);
    assert!(state.attempts.is_empty());
    assert_eq!(state.finalizations.len(), 1);
    assert_eq!(state.finalizations[0].attempt_count, 0);
    assert_eq!(state.finalizations[0].provider, None);
    assert_eq!(
        state.finalizations[0].send_state,
        UpstreamSendState::NotSent
    );
    assert_eq!(
        state.finalizations[0].error_kind,
        Some(GatewayErrorKind::Timeout)
    );
}

#[test]
fn preparation_failures_preserve_the_error_when_observation_writes_fail() {
    for failure in [
        None,
        Some(StoreWriteFailure::Create),
        Some(StoreWriteFailure::Finalize),
    ] {
        let operation = generate_operation();
        let store = Arc::new(failure.map_or_else(FakeStore::default, FakeStore::failing));
        let (coordinator, store, provider) = coordinator_with_store(
            vec![Script::Error(ProviderError::new(
                ProviderErrorKind::ProviderInfrastructureUnavailable,
                UpstreamSendState::NotSent,
            ))],
            store,
        );
        let mut session = block_on(coordinator.start(
            model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
            operation.clone(),
            plan(&operation),
            None,
            None,
            CancellationToken::new(),
        ))
        .unwrap();

        assert!(matches!(
            block_on(session.next_event()),
            Err(EngineError::Provider(ref error))
                if error.kind() == ProviderErrorKind::ProviderInfrastructureUnavailable
        ));
        assert!(session.is_finalized());
        let charge = session.budget_charge();
        block_on(session.cancel_and_finalize()).unwrap();
        assert!(block_on(session.next_event()).unwrap().is_none());
        assert_eq!(session.budget_charge().completed_at, charge.completed_at);
        assert_eq!(charge.amount_usd.scaled(), 0);
        assert_eq!(provider.contexts.lock().unwrap().len(), 1);
        let state = store.state.lock().unwrap();
        assert!(state.attempts.is_empty());
        assert_eq!(
            state.created,
            usize::from(failure != Some(StoreWriteFailure::Create))
        );
        assert_eq!(state.finalizations.len(), usize::from(failure.is_none()));
    }
}

#[test]
fn interrupted_early_finalization_resumes_the_same_write_and_keeps_the_original_failure() {
    block_on(async {
        for create in [true, false] {
            for detach in [true, false] {
                let (release, gate) = oneshot::channel();
                let store = Arc::new(if create {
                    FakeStore {
                        create_gate: Mutex::new(Some(gate)),
                        ..FakeStore::default()
                    }
                } else {
                    FakeStore {
                        finalize_gate: Mutex::new(Some(gate)),
                        ..FakeStore::default()
                    }
                });
                let operation = generate_operation();
                let (coordinator, store, provider) = coordinator_with_store(
                    vec![Script::Error(ProviderError::new(
                        ProviderErrorKind::NoEligibleAccount,
                        UpstreamSendState::NotSent,
                    ))],
                    store,
                );
                let mut session = coordinator
                    .start(
                        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
                        operation.clone(),
                        plan(&operation),
                        None,
                        None,
                        CancellationToken::new(),
                    )
                    .await
                    .unwrap();
                for _ in 0..2 {
                    let mut next = Box::pin(session.next_event());
                    assert!(futures::poll!(next.as_mut()).is_pending());
                    drop(next);
                    assert!(!session.is_finalized());
                    assert_eq!(provider.contexts.lock().unwrap().len(), 1);
                }
                let completed_at = session.budget_charge().completed_at;
                release
                    .send(())
                    .expect("original write must still be alive");
                if detach {
                    session.cancel_and_finalize().await.unwrap();
                } else {
                    assert!(session.next_event().await.unwrap().is_none());
                }
                assert!(session.is_finalized());
                session.cancel_and_finalize().await.unwrap();
                assert_eq!(session.budget_charge().completed_at, completed_at);
                let state = store.state.lock().unwrap();
                assert_eq!(state.created, 1);
                assert!(state.attempts.is_empty());
                assert_eq!(state.finalizations.len(), 1);
                assert_eq!(state.finalizations[0].outcome, ExecutionOutcome::Failed);
                assert_eq!(
                    state.finalizations[0].error_kind,
                    Some(GatewayErrorKind::NoAvailableProvider)
                );
                let trace: Value = serde_json::from_str(
                    state.finalizations[0]
                        .diagnostic_trace_json
                        .as_deref()
                        .unwrap(),
                )
                .unwrap();
                assert_eq!(
                    trace["events"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter(|event| event["stage"] == "request.finished")
                        .count(),
                    1
                );
            }
        }
    });
}

#[test]
fn cancellation_before_or_during_preparation_records_a_zero_attempt_terminal_request() {
    block_on(async {
        for (before_start, before_poll) in [(true, true), (false, true), (false, false)] {
            let operation = generate_operation();
            let (coordinator, store, provider) = coordinator(vec![Script::Pending]);
            let cancellation = CancellationToken::new();
            if before_start {
                cancellation.cancel();
            }
            let result = coordinator
                .start(
                    model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
                    operation.clone(),
                    plan(&operation),
                    None,
                    None,
                    cancellation.clone(),
                )
                .await;
            if before_start {
                assert!(matches!(result, Err(EngineError::Cancelled)));
                assert!(provider.contexts.lock().unwrap().is_empty());
            } else if before_poll {
                let mut session = result.unwrap();
                cancellation.cancel();
                assert!(matches!(
                    session.next_event().await,
                    Err(EngineError::Cancelled)
                ));
                assert!(provider.contexts.lock().unwrap().is_empty());
            } else {
                let mut session = result.unwrap();
                let mut next = Box::pin(session.next_event());
                assert!(futures::poll!(next.as_mut()).is_pending());
                cancellation.cancel();
                assert!(matches!(next.await, Err(EngineError::Cancelled)));
                assert!(session.is_finalized());
                session.cancel_and_finalize().await.unwrap();
                assert_eq!(provider.contexts.lock().unwrap().len(), 1);
            }
            let state = store.state.lock().unwrap();
            assert_eq!(state.created, 1);
            assert!(state.attempts.is_empty());
            assert_eq!(state.finalizations.len(), 1);
            assert_eq!(state.finalizations[0].outcome, ExecutionOutcome::Cancelled);
            assert_eq!(
                state.finalizations[0].send_state,
                UpstreamSendState::NotSent
            );
            assert_eq!(state.finalizations[0].attempt_count, 0);
            assert_eq!(
                state.finalizations[0].provider,
                (!before_poll).then(|| builtin_identity("openai", "generate"))
            );
            assert!(state.finalizations[0].provider_account_ref.is_none());
            assert!(state.finalizations[0].upstream_model_id.is_none());
            assert!(state.finalizations[0].upstream_transport.is_none());
        }
    });
}

#[test]
fn deadline_during_preparation_records_failure_without_an_upstream_attempt() {
    let operation = generate_operation();
    let (coordinator, store, provider) = coordinator(vec![Script::Pending]);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_millis(300)),
        operation.clone(),
        plan(&operation),
        None,
        None,
        CancellationToken::new(),
    ))
    .unwrap();
    assert!(matches!(
        block_on(session.next_event()),
        Err(EngineError::Deadline)
    ));
    assert!(session.is_finalized());
    assert_eq!(provider.contexts.lock().unwrap().len(), 1);
    let state = store.state.lock().unwrap();
    assert_eq!(state.created, 1);
    assert!(state.attempts.is_empty());
    assert_eq!(state.finalizations.len(), 1);
    assert_eq!(
        state.finalizations[0].error_kind,
        Some(GatewayErrorKind::Timeout)
    );
    assert_eq!(state.finalizations[0].attempt_count, 0);
    assert_eq!(
        state.finalizations[0].send_state,
        UpstreamSendState::NotSent
    );
}

#[test]
fn pre_stream_send_facts_cannot_be_rewritten_as_a_zero_attempt_not_sent_request() {
    for send_state in [UpstreamSendState::Sent, UpstreamSendState::Ambiguous] {
        let operation = generate_operation();
        let (coordinator, store, _) = coordinator(vec![Script::Error(ProviderError::new(
            ProviderErrorKind::Transport,
            send_state,
        ))]);
        let mut session = block_on(coordinator.start(
            model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
            operation.clone(),
            plan(&operation),
            None,
            None,
            CancellationToken::new(),
        ))
        .unwrap();
        assert!(matches!(
            block_on(session.next_event()),
            Err(EngineError::Provider(ref error)) if error.send_state() == send_state
        ));
        assert!(session.is_finalized());
        block_on(session.cancel_and_finalize()).unwrap();
        let state = store.state.lock().unwrap();
        assert_eq!(state.created, 0);
        assert!(state.attempts.is_empty());
        assert!(state.finalizations.is_empty());
    }
}

#[test]
fn failed_first_attempt_write_is_not_replaced_with_a_fabricated_zero_attempt_record() {
    let operation = generate_operation();
    let (coordinator, store, _) = coordinator_with_store(
        vec![Script::Stream {
            account_id: "acct_first",
            items: vec![Err(ProviderError::new(
                ProviderErrorKind::Transport,
                UpstreamSendState::Sent,
            ))],
        }],
        Arc::new(FakeStore::failing(StoreWriteFailure::Create)),
    );
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation.clone(),
        plan(&operation),
        None,
        None,
        CancellationToken::new(),
    ))
    .unwrap();
    assert!(matches!(
        block_on(session.next_event()),
        Err(EngineError::Provider(_))
    ));
    assert!(session.is_finalized());
    let state = store.state.lock().unwrap();
    assert_eq!(state.created, 0);
    assert!(state.finalizations.is_empty());
}

#[test]
fn interrupted_first_attempt_write_never_restarts_selection_or_creates_a_zero_attempt_request() {
    block_on(async {
        for cancel in [true, false] {
            let (release, gate) = oneshot::channel();
            let operation = generate_operation();
            let (coordinator, store, provider) = coordinator_with_store(
                vec![Script::Stream {
                    account_id: "acct_first",
                    items: complete_stream(None),
                }],
                Arc::new(FakeStore {
                    create_gate: Mutex::new(Some(gate)),
                    ..FakeStore::default()
                }),
            );
            let mut session = coordinator
                .start(
                    model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
                    operation.clone(),
                    plan(&operation),
                    None,
                    None,
                    CancellationToken::new(),
                )
                .await
                .unwrap();
            let mut next = Box::pin(session.next_event());
            assert!(futures::poll!(next.as_mut()).is_pending());
            drop(next);
            assert_eq!(store.state.lock().unwrap().created, 1);
            assert_eq!(provider.released_leases.load(Ordering::SeqCst), 0);
            // 首写属于可丢弃观测；丢失返回确认后不臆测入库成功，也不能退回零次重新创建
            assert!(release.send(()).is_err());
            if cancel {
                session.cancel_and_finalize().await.unwrap();
            } else {
                session.collect_uncommitted().await.unwrap();
                session.commit_downstream(Some(200)).await.unwrap();
            }
            assert!(session.is_finalized());
            assert_eq!(provider.contexts.lock().unwrap().len(), 1);
            let trace = session.trace().snapshot().unwrap();
            let events = trace["events"].as_array().unwrap();
            assert_eq!(events.last().unwrap()["data"]["attempts"], 1);
            let state = store.state.lock().unwrap();
            assert_eq!(state.created, 1);
            assert!(state.finalizations.is_empty());
            drop(state);
            drop(session);
            assert_eq!(provider.released_leases.load(Ordering::SeqCst), 1);
        }
    });
}

#[test]
fn interrupted_stream_failure_preserves_the_original_attempt_and_retry_decision() {
    block_on(async {
        for (retryable, intermediate) in [(false, false), (true, false), (true, true)] {
            let (release, gate) = oneshot::channel();
            let operation = generate_operation();
            let mut items = Vec::new();
            if !retryable {
                items.push(Ok(GatewayEvent::Started(ResponseMeta::new(
                    "original", "gpt-5",
                ))));
            }
            items.push(Err(ProviderError::new(
                ProviderErrorKind::Transport,
                if retryable {
                    UpstreamSendState::NotSent
                } else {
                    UpstreamSendState::Sent
                },
            )));
            let (coordinator, store, provider) = coordinator_with_store(
                vec![
                    Script::Stream {
                        account_id: "acct_first",
                        items,
                    },
                    Script::Stream {
                        account_id: "acct_second",
                        items: complete_stream(None),
                    },
                ],
                Arc::new(FakeStore::default()),
            );
            let mut session = coordinator
                .start(
                    model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
                    operation.clone(),
                    plan(&operation),
                    None,
                    None,
                    CancellationToken::new(),
                )
                .await
                .unwrap();
            if !retryable {
                session.next_event().await.unwrap().unwrap();
                session.commit_downstream(Some(200)).await.unwrap();
            }
            if intermediate {
                *store.intermediate_gate.lock().unwrap() = Some(gate);
            } else {
                *store.send_gate.lock().unwrap() = Some(gate);
            }
            let mut next = Box::pin(session.next_event());
            assert!(futures::poll!(next.as_mut()).is_pending());
            drop(next);
            let mut resumed = Box::pin(session.next_event());
            assert!(futures::poll!(resumed.as_mut()).is_pending());
            assert_eq!(provider.contexts.lock().unwrap().len(), 1);
            assert_eq!(provider.released_leases.load(Ordering::SeqCst), 1);
            release
                .send(())
                .expect("the original write still owns its receiver");
            let result = resumed.await;
            if retryable {
                assert!(result.unwrap().is_some());
                assert_eq!(provider.contexts.lock().unwrap().len(), 2);
                assert_eq!(store.state.lock().unwrap().intermediate_failures, 1);
            } else {
                let Err(EngineError::Provider(error)) = result else {
                    panic!("original failure must be returned")
                };
                assert_eq!(error.kind(), ProviderErrorKind::Transport);
                assert_eq!(error.send_state(), UpstreamSendState::Sent);
                assert_eq!(provider.contexts.lock().unwrap().len(), 1);
                assert_eq!(
                    store.state.lock().unwrap().finalizations[0].outcome,
                    ExecutionOutcome::Incomplete
                );
            }
            drop(session);
            assert_eq!(
                provider.released_leases.load(Ordering::SeqCst),
                if retryable { 2 } else { 1 }
            );
        }
    });
}

#[test]
fn rejected_canonical_event_does_not_contribute_metering() {
    block_on(async {
        let operation = generate_operation();
        let meta = ResponseMeta::new("duplicate", "gpt-5");
        let event = ProviderEvent::canonical(GatewayEvent::Started(meta.clone()))
            .with_fact(GatewayEvent::CalculatedCost(
                CalculatedCost::from_usd_ticks(25).unwrap(),
            ))
            .with_fact(GatewayEvent::Started(meta));
        let (coordinator, store, _) = coordinator(vec![Script::ObservedStream {
            account_id: "acct_first",
            items: vec![Ok(event)],
        }]);
        let route = plan(&operation);
        let mut session = coordinator
            .start(
                model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
                operation,
                route,
                None,
                None,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(matches!(
            session.next_event().await,
            Err(EngineError::Provider(error)) if error.kind() == ProviderErrorKind::Protocol
        ));
        assert_eq!(session.budget_charge().amount_usd.scaled(), 0);
        assert_eq!(
            store.state.lock().unwrap().finalizations[0].cost_ticks,
            None
        );
    });
}

#[test]
fn cancelling_the_first_send_write_keeps_the_entire_validated_event() {
    block_on(async {
        let (release, gate) = oneshot::channel();
        let operation = generate_operation();
        let meta = ResponseMeta::new("charged", "gpt-5");
        let event = ProviderEvent::canonical(GatewayEvent::Started(meta.clone()))
            .with_fact(GatewayEvent::Usage(Usage {
                total_tokens: Some(7),
                ..Usage::new()
            }))
            .with_fact(GatewayEvent::CalculatedCost(
                CalculatedCost::from_usd_ticks(25).unwrap(),
            ))
            .with_fact(GatewayEvent::Completed(meta));
        let (coordinator, store, provider) = coordinator(vec![Script::ObservedStream {
            account_id: "acct_first",
            items: vec![Ok(event)],
        }]);
        let mut session = coordinator
            .start(
                model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
                operation.clone(),
                plan(&operation),
                None,
                None,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        *store.send_gate.lock().unwrap() = Some(gate);
        let mut next = Box::pin(session.next_event());
        assert!(futures::poll!(next.as_mut()).is_pending());
        drop(next);
        session.cancel_and_finalize().await.unwrap();
        assert!(release.is_canceled());
        assert_eq!(session.budget_charge().amount_usd.scaled(), 25);
        let state = store.state.lock().unwrap();
        assert_eq!(state.finalizations.len(), 1);
        let result = &state.finalizations[0];
        assert_eq!(result.outcome, ExecutionOutcome::Cancelled);
        assert_eq!(result.send_state, UpstreamSendState::Sent);
        assert_eq!(result.total_tokens, Some(7));
        assert_eq!(result.cost_ticks, Some(25));
        assert!(!result.committed);
        assert_eq!(provider.contexts.lock().unwrap().len(), 1);
    });
}

#[test]
fn cancelling_a_pending_failure_write_keeps_atomic_usage_and_cost() {
    block_on(async {
        for intermediate in [false, true] {
            let (release, gate) = oneshot::channel();
            let operation = generate_operation();
            let mut failure = bare_atomic_response_failed("charged-failure");
            let mut events = failure.take_atomic_client_events();
            events.extend([
                ProviderEvent::observation(
                    ProviderResponseObservation::new(UpstreamTransport::new("http_sse").unwrap())
                        .with_status_code(429)
                        .with_request_id(OpaqueUpstreamValue::new("charged-upstream"))
                        .with_timings(ProviderResponseTimings {
                            headers_ms: Some(13),
                            ..ProviderResponseTimings::default()
                        }),
                ),
                ProviderEvent::canonical(GatewayEvent::Usage(Usage {
                    total_tokens: Some(7),
                    ..Usage::new()
                })),
                ProviderEvent::canonical(GatewayEvent::ProviderCost(
                    ProviderReportedCost::from_usd_ticks(25).unwrap(),
                )),
            ]);
            let (coordinator, store, provider) = coordinator(vec![Script::Stream {
                account_id: "acct_first",
                items: vec![Err(failure.with_atomic_client_events(events))],
            }]);
            let mut session = coordinator
                .start(
                    model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
                    operation.clone(),
                    plan(&operation),
                    None,
                    None,
                    CancellationToken::new(),
                )
                .await
                .unwrap();
            if intermediate {
                *store.intermediate_gate.lock().unwrap() = Some(gate);
            } else {
                *store.send_gate.lock().unwrap() = Some(gate);
            }
            let mut next = Box::pin(session.next_event());
            assert!(futures::poll!(next.as_mut()).is_pending());
            drop(next);
            session.cancel_and_finalize().await.unwrap();
            assert!(
                release.is_canceled(),
                "explicit cancellation drops the pending write"
            );
            assert_eq!(session.budget_charge().amount_usd.scaled(), 25);
            let state = store.state.lock().unwrap();
            assert_eq!(state.finalizations.len(), 1);
            assert_eq!(state.finalizations[0].total_tokens, Some(7));
            assert_eq!(state.finalizations[0].cost_ticks, Some(25));
            assert_eq!(state.finalizations[0].send_state, UpstreamSendState::Sent);
            assert_eq!(state.finalizations[0].upstream_status_code, Some(429));
            assert_eq!(state.finalizations[0].headers_ms, Some(13));
            assert_eq!(
                state.finalizations[0].upstream_request_id.as_deref(),
                Some("charged-upstream")
            );
            drop(state);
            drop(session);
            assert_eq!(provider.contexts.lock().unwrap().len(), 1);
            assert_eq!(provider.released_leases.load(Ordering::SeqCst), 1);
        }
    });
}

#[test]
fn rejected_cold_stream_releases_its_lease_before_waiting_for_observation_writes() {
    block_on(async {
        let (release, gate) = oneshot::channel();
        let operation = generate_operation();
        let (coordinator, store, provider) = coordinator_with_store(
            vec![Script::Stream {
                account_id: "acct_wrong",
                items: complete_stream(None),
            }],
            Arc::new(FakeStore {
                create_gate: Mutex::new(Some(gate)),
                ..FakeStore::default()
            }),
        );
        let mut session = coordinator
            .start(
                model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
                operation.clone(),
                plan(&operation),
                Some(ProviderAccountId::new("acct_required").unwrap()),
                None,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let mut next = Box::pin(session.next_event());
        assert!(futures::poll!(next.as_mut()).is_pending());
        assert_eq!(provider.released_leases.load(Ordering::SeqCst), 1);
        release.send(()).unwrap();
        assert!(matches!(
            next.await,
            Err(EngineError::RequiredAccountMismatch)
        ));
        let state = store.state.lock().unwrap();
        assert_eq!(state.created, 1);
        assert!(state.attempts.is_empty());
        assert_eq!(state.finalizations[0].attempt_count, 0);
    });
}

#[test]
fn charged_terminal_write_resumes_without_replacing_success_failure_or_send_facts() {
    block_on(async {
        for failed in [true, false] {
            for cancel in [true, false] {
                let (release, gate) = oneshot::channel();
                let operation = generate_operation();
                let mut items = vec![
                    Ok(GatewayEvent::Started(ResponseMeta::new(
                        "charged-response",
                        "gpt-5",
                    ))),
                    Ok(GatewayEvent::ProviderCost(
                        ProviderReportedCost::from_usd_ticks(25).unwrap(),
                    )),
                ];
                items.push(if failed {
                    Err(ProviderError::new(
                        ProviderErrorKind::Unavailable,
                        UpstreamSendState::Sent,
                    ))
                } else {
                    Ok(GatewayEvent::Completed(ResponseMeta::new(
                        "charged-response",
                        "gpt-5",
                    )))
                });
                let (coordinator, store, provider) = coordinator_with_store(
                    vec![Script::Stream {
                        account_id: "acct_first",
                        items,
                    }],
                    Arc::new(FakeStore {
                        finalize_gate: Mutex::new(Some(gate)),
                        ..FakeStore::default()
                    }),
                );
                let mut session = coordinator
                    .start(
                        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
                        operation.clone(),
                        plan(&operation),
                        None,
                        None,
                        CancellationToken::new(),
                    )
                    .await
                    .unwrap();
                if failed {
                    let mut collect = Box::pin(session.collect_uncommitted());
                    assert!(futures::poll!(collect.as_mut()).is_pending());
                } else {
                    session.collect_uncommitted().await.unwrap();
                    assert_eq!(provider.released_leases.load(Ordering::SeqCst), 1);
                    let mut commit = Box::pin(session.commit_downstream(Some(200)));
                    assert!(futures::poll!(commit.as_mut()).is_pending());
                }
                assert!(!session.is_finalized());
                let charge = session.budget_charge();
                assert_eq!(charge.amount_usd.scaled(), 25);
                release
                    .send(())
                    .expect("the original finalization still owns its gate");
                if cancel {
                    session.cancel_and_finalize().await.unwrap();
                } else {
                    assert!(session.next_event().await.unwrap().is_none());
                }
                assert!(session.is_finalized());
                assert_eq!(session.budget_charge().amount_usd, charge.amount_usd);
                assert_eq!(session.budget_charge().completed_at, charge.completed_at);
                assert_eq!(provider.contexts.lock().unwrap().len(), 1);
                let state = store.state.lock().unwrap();
                assert_eq!(state.created, 1);
                assert_eq!(state.attempts.len(), 1);
                assert_eq!(state.finalizations.len(), 1);
                let finalization = &state.finalizations[0];
                assert_eq!(finalization.attempt_count, 1);
                assert_eq!(finalization.send_state, UpstreamSendState::Sent);
                assert_eq!(finalization.cost_ticks, Some(25));
                assert_eq!(
                    finalization.outcome,
                    if failed {
                        ExecutionOutcome::Failed
                    } else {
                        ExecutionOutcome::Succeeded
                    }
                );
            }
        }
    });
}

#[test]
fn deadline_after_commit_is_persisted_as_incomplete() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let (coordinator, store, provider) = coordinator(vec![Script::HangingStream {
        account_id: "acct_first",
        items: vec![Ok(GatewayEvent::Started(ResponseMeta::new(
            "response-1",
            "gpt-5",
        )))],
    }]);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_millis(300)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .expect("start execution");
    let first = block_on(session.next_event())
        .expect("first event")
        .expect("started event");
    assert_eq!(
        first.commit_requirement(),
        CommitRequirement::CommitBeforeDelivery
    );
    block_on(session.commit_downstream(Some(200))).expect("commit started event");

    let error = block_on(session.next_event()).expect_err("deadline elapses mid-stream");

    assert!(matches!(error, EngineError::Deadline));
    assert_eq!(provider.released_leases.load(Ordering::SeqCst), 1);
    let state = store.state.lock().expect("store lock");
    assert_eq!(state.finalizations[0].outcome, ExecutionOutcome::Incomplete);
    assert!(state.finalizations[0].committed);
}

#[test]
fn deadline_before_first_event_is_persisted_as_failed_attempt() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let (coordinator, store, _) = coordinator(vec![Script::HangingStream {
        account_id: "acct_first",
        items: Vec::new(),
    }]);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_millis(300)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .expect("start execution");

    let error = block_on(session.next_event()).expect_err("deadline elapses before first event");

    assert!(matches!(error, EngineError::Deadline));
    let state = store.state.lock().expect("store lock");
    assert_eq!(state.attempts.len(), 1);
    assert_eq!(state.finalizations[0].outcome, ExecutionOutcome::Failed);
    assert!(!state.finalizations[0].committed);
}

#[test]
fn global_location_and_group_fast_policy_reach_every_account_retry() {
    use gateway_core::routing::{AccountGroupId, RoutingGroupSnapshot};

    for mode in [
        FastMode::Default,
        FastMode::Enabled,
        FastMode::Ultrafast,
        FastMode::Disabled,
    ] {
        let operation = generate_operation();
        let location = gateway_core::account::RequestLocation {
            timezone: "Asia/Tokyo".parse().unwrap(),
            ..Default::default()
        };
        let kind = ProviderKind::new("openai").unwrap();
        let first_group = AccountGroupId::new(format!("grp_{:032x}", 1)).unwrap();
        let second_group = AccountGroupId::new(format!("grp_{:032x}", 2)).unwrap();
        let second_mode = if mode == FastMode::Disabled {
            FastMode::Default
        } else {
            FastMode::Disabled
        };
        let directory = Arc::new(
            RuntimeAccountDirectory::new(
                [
                    ("acct_first", first_group.clone()),
                    ("acct_second", second_group.clone()),
                ]
                .into_iter()
                .map(|(account, group)| {
                    (
                        ProviderAccountId::new(account).unwrap(),
                        RuntimeAccount::new(kind.clone(), BTreeSet::from([group])),
                    )
                })
                .collect(),
            )
            .with_group_fast_modes(BTreeMap::from([
                (first_group.clone(), mode),
                (second_group.clone(), second_mode),
            ])),
        );
        let scope = Arc::new(FrozenAccountScope::new(
            Arc::clone(&directory),
            ClientRoutingScope::restricted(
                vec![
                    RoutingGroupSnapshot::new(first_group.clone(), "A".into()),
                    RoutingGroupSnapshot::new(second_group.clone(), "B".into()),
                ],
                BTreeSet::from([first_group, second_group]),
                BTreeSet::from([kind.clone()]),
            )
            .unwrap(),
        ));
        let route_plan = RuntimeSnapshot::new(
            ConfigRevision::new(1).unwrap(),
            gateway_core::settings::SettingsValues::new(2, "smart", Default::default(), None, None)
                .with_request_location(location.clone(), true),
            vec![kind.clone()],
            vec![ProviderModel::new(
                kind,
                UpstreamModelId::new("gpt-5").unwrap(),
                ModelCapabilities::new(BTreeSet::from([operation.kind()]), Some(32_000)),
            )],
            Vec::new(),
        )
        .unwrap()
        .with_account_directory(directory)
        .plan(
            &PublicModelId::new("gpt-5").unwrap(),
            &operation,
            Arc::clone(&scope),
            &RoutingContext::default(),
        )
        .unwrap();
        let (coordinator, _, provider) = coordinator(vec![
            Script::Stream {
                account_id: "acct_first",
                items: vec![Err(ProviderError::new(
                    ProviderErrorKind::RateLimited,
                    UpstreamSendState::Sent,
                )
                .with_status(429)
                .with_replay_safe())],
            },
            Script::Stream {
                account_id: "acct_second",
                items: complete_stream(None),
            },
        ]);
        let mut session = block_on(coordinator.start(
            model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
            operation,
            route_plan,
            None,
            None,
            CancellationToken::new(),
        ))
        .unwrap();
        block_on(session.collect_uncommitted()).unwrap();
        block_on(session.commit_downstream(Some(200))).unwrap();
        let contexts = provider.contexts.lock().unwrap();
        assert_eq!(contexts.len(), 2);
        for (context, account, expected) in [
            (&contexts[0], "acct_first", mode),
            (&contexts[1], "acct_second", second_mode),
        ] {
            assert_eq!(context.request_location(), Some(&location));
            assert!(Arc::ptr_eq(context.account_scope().unwrap(), &scope));
            assert_eq!(
                context.fast_mode_for_account(&ProviderAccountId::new(account).unwrap(), "gpt-5"),
                expected,
            );
        }
    }
}

#[test]
fn profile_preparation_failure_is_traced_and_finalized_without_starting_an_attempt() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let (coordinator, store, provider) = coordinator(vec![]);
    *provider.default_profile_error.lock().unwrap() = Some(
        ProviderError::new(ProviderErrorKind::Unavailable, UpstreamSendState::NotSent)
            .with_diagnostic(
                gateway_core::error::ProviderDiagnostic::new("Profile release unavailable")
                    .with_classification("prepare", "request_profile_release_unavailable"),
            ),
    );
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .unwrap();
    assert!(block_on(session.collect_uncommitted()).is_err());
    assert!(provider.contexts.lock().unwrap().is_empty());
    let state = store.state.lock().unwrap();
    assert_eq!(state.finalizations.len(), 1);
    assert_eq!(
        state.finalizations[0].provider,
        Some(builtin_identity("openai", "generate"))
    );
    let trace: Value = serde_json::from_str(
        state.finalizations[0]
            .diagnostic_trace_json
            .as_deref()
            .unwrap(),
    )
    .unwrap();
    let events = trace["events"].as_array().unwrap();
    let failure = events
        .iter()
        .find(|event| event["stage"] == "attempt.failed")
        .unwrap();
    assert_eq!(failure["attemptIndex"], 0);
    assert_eq!(
        failure["data"]["diagnostic"]["code"],
        "request_profile_release_unavailable"
    );
    assert_eq!(
        failure["data"]["diagnostic"]["message"],
        "Profile release unavailable"
    );
    assert!(
        events
            .iter()
            .all(|event| event["stage"] != "attempt.started")
    );
}

#[test]
fn first_resolved_profile_is_frozen_across_account_retries() {
    use gateway_core::account::OpaqueProviderData;
    let operation = generate_operation();
    let route_plan = plan_with_profiles(
        &operation,
        plan(&operation).account_selection_policy(),
        Default::default(),
        FastMode::Default,
        BTreeMap::from([(
            ProviderKind::new("openai").unwrap(),
            OpaqueProviderData::new(
                json!({"selection":"key-override"})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )]),
    );
    let (coordinator, _, provider) = coordinator(vec![
        Script::Stream {
            account_id: "acct_first",
            items: vec![Err(ProviderError::new(
                ProviderErrorKind::RateLimited,
                UpstreamSendState::Sent,
            )
            .with_status(429)
            .with_replay_safe())],
        },
        Script::Stream {
            account_id: "acct_second",
            items: complete_stream(None),
        },
    ]);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .unwrap();
    block_on(session.collect_uncommitted()).unwrap();
    let contexts = provider.contexts.lock().unwrap();
    assert_eq!(contexts.len(), 2);
    let first = contexts[0].request_profile().unwrap();
    assert_eq!(first.expose_to_provider()["generation"], 1);
    assert_eq!(contexts[1].request_profile(), Some(first));
}

#[test]
fn provider_default_profile_is_applied_once_and_frozen_across_account_retries() {
    use gateway_core::account::OpaqueProviderData;
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let (coordinator, _, provider) = coordinator(vec![
        Script::Stream {
            account_id: "acct_first",
            items: vec![Err(ProviderError::new(
                ProviderErrorKind::RateLimited,
                UpstreamSendState::Sent,
            )
            .with_status(429)
            .with_replay_safe())],
        },
        Script::Stream {
            account_id: "acct_second",
            items: complete_stream(None),
        },
    ]);
    *provider.default_profile.lock().unwrap() = Some(OpaqueProviderData::new(
        json!({"selection":"configured-default"})
            .as_object()
            .unwrap()
            .clone(),
    ));
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .unwrap();
    block_on(session.collect_uncommitted()).unwrap();
    let contexts = provider.contexts.lock().unwrap();
    assert_eq!(provider.default_profile_calls.load(Ordering::SeqCst), 1);
    assert_eq!(contexts.len(), 2);
    let first = contexts[0].request_profile().unwrap();
    assert_eq!(
        first.expose_to_provider()["selection"],
        "configured-default"
    );
    assert_eq!(contexts[1].request_profile(), Some(first));
}

#[test]
fn connection_recovery_rotates_only_after_retrying_the_first_account() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let failure = || Script::Stream {
        account_id: "acct_first",
        items: vec![Err(ProviderError::new(
            ProviderErrorKind::Transport,
            UpstreamSendState::NotSent,
        )
        .with_connection_retry(AttemptTransport::Fallback))],
    };
    let (coordinator, store, provider) = coordinator(vec![
        failure(),
        failure(),
        Script::Stream {
            account_id: "acct_second",
            items: complete_stream(None),
        },
    ]);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .unwrap();
    block_on(session.collect_uncommitted()).unwrap();
    block_on(session.commit_downstream(Some(200))).unwrap();
    let contexts = provider.contexts.lock().unwrap();
    assert_eq!(contexts.len(), 3);
    let first = ProviderAccountId::new("acct_first").unwrap();
    assert_eq!(contexts[1].required_account(), Some(&first));
    assert!(!contexts[1].excluded_accounts().contains(&first));
    assert!(contexts[2].required_account().is_none());
    assert!(contexts[2].excluded_accounts().contains(&first));
    for context in contexts.iter().skip(1) {
        assert_eq!(context.transport(), AttemptTransport::Fallback);
    }
    assert_eq!(store.state.lock().unwrap().intermediate_failures, 2);
    assert_eq!(provider.released_leases.load(Ordering::SeqCst), 3);
}

#[test]
fn connection_recovery_keeps_one_account_and_http_transport_until_success() {
    let cases = [
        ProviderErrorKind::NoEligibleAccount,
        ProviderErrorKind::AccountCapacityUnavailable,
        ProviderErrorKind::AccountPoolQuotaExhausted,
        ProviderErrorKind::QuotaExhausted,
        ProviderErrorKind::ConcurrencyQueueFull,
        ProviderErrorKind::ConcurrencyQueueTimeout,
    ];
    // 各场景独立持有存储与 Provider，并发等待各自的真实连接退避
    block_on(futures::future::join_all(cases.into_iter().map(
        |unavailable| async move {
            let operation = generate_operation();
            let route_plan = plan(&operation);
            let failure = || Script::Stream {
                account_id: "acct_only",
                items: vec![Err(ProviderError::new(
                    ProviderErrorKind::Transport,
                    UpstreamSendState::NotSent,
                )
                .with_connection_retry(AttemptTransport::Fallback))],
            };
            let (coordinator, store, provider) = coordinator(vec![
                failure(),
                failure(),
                Script::Error(ProviderError::new(unavailable, UpstreamSendState::NotSent)),
                failure(),
                Script::Stream {
                    account_id: "acct_only",
                    items: complete_stream(None),
                },
            ]);
            let mut session = coordinator
                .start(
                    model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
                    operation,
                    route_plan,
                    None,
                    None,
                    CancellationToken::new(),
                )
                .await
                .unwrap();
            session.collect_uncommitted().await.unwrap();
            session.commit_downstream(Some(200)).await.unwrap();
            let contexts = provider.contexts.lock().unwrap();
            assert_eq!(contexts.len(), 5);
            let account = ProviderAccountId::new("acct_only").unwrap();
            assert!(contexts[2].required_account().is_none());
            assert!(contexts[2].excluded_accounts().contains(&account));
            assert_eq!(contexts[2].transport(), AttemptTransport::Fallback);
            for index in [1, 3, 4] {
                let context = &contexts[index];
                assert_eq!(context.required_account(), Some(&account));
                assert_eq!(context.transport(), AttemptTransport::Fallback);
                assert!(!context.excluded_accounts().contains(&account));
            }
            let state = store.state.lock().unwrap();
            assert_eq!(state.intermediate_failures, 3);
            assert_eq!(state.finalizations[0].outcome, ExecutionOutcome::Succeeded);
            assert_eq!(provider.released_leases.load(Ordering::SeqCst), 4);
        },
    )));
}

#[test]
fn connection_rotation_does_not_bypass_selection_replay_prohibition() {
    for send_state in [
        UpstreamSendState::NotSent,
        UpstreamSendState::Sent,
        UpstreamSendState::Ambiguous,
    ] {
        let operation = generate_operation();
        let route_plan = plan(&operation);
        let failure = || Script::Stream {
            account_id: "acct_first",
            items: vec![Err(ProviderError::new(
                ProviderErrorKind::Transport,
                UpstreamSendState::NotSent,
            )
            .with_connection_retry(AttemptTransport::Fallback))],
        };
        let selection_error = ProviderError::new(ProviderErrorKind::NoEligibleAccount, send_state);
        let selection_error = if send_state == UpstreamSendState::NotSent {
            selection_error.with_retry_prohibited()
        } else {
            selection_error
        };
        let (coordinator, _, provider) =
            coordinator(vec![failure(), failure(), Script::Error(selection_error)]);
        let mut session = block_on(coordinator.start(
            model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
            operation,
            route_plan,
            None,
            None,
            CancellationToken::new(),
        ))
        .unwrap();
        assert!(block_on(session.collect_uncommitted()).is_err());
        assert_eq!(provider.contexts.lock().unwrap().len(), 3);
        assert_eq!(provider.released_leases.load(Ordering::SeqCst), 2);
    }
}

#[test]
fn connection_recovery_does_not_delay_existing_account_rotation() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let (coordinator, store, provider) = coordinator(vec![
        Script::Stream {
            account_id: "acct_first",
            items: vec![Err(ProviderError::new(
                ProviderErrorKind::Transport,
                UpstreamSendState::NotSent,
            )
            .with_connection_retry(AttemptTransport::Fallback))],
        },
        Script::Stream {
            account_id: "acct_first",
            items: vec![Err(ProviderError::new(
                ProviderErrorKind::RateLimited,
                UpstreamSendState::Sent,
            )
            .with_status(429)
            .with_replay_safe())],
        },
        Script::Stream {
            account_id: "acct_second",
            items: complete_stream(None),
        },
    ]);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .unwrap();
    block_on(session.collect_uncommitted()).unwrap();
    block_on(session.commit_downstream(Some(200))).unwrap();
    let contexts = provider.contexts.lock().unwrap();
    assert_eq!(contexts.len(), 3);
    let first = ProviderAccountId::new("acct_first").unwrap();
    // 临时建连失败先在原账号恢复，后续明确可重放的限流拒绝仍按已有规则换号
    assert_eq!(contexts[1].required_account(), Some(&first));
    assert_eq!(contexts[1].transport(), AttemptTransport::Fallback);
    assert!(!contexts[1].excluded_accounts().contains(&first));
    assert!(contexts[2].required_account().is_none());
    assert_eq!(contexts[2].transport(), AttemptTransport::Default);
    assert!(contexts[2].excluded_accounts().contains(&first));
    let state = store.state.lock().unwrap();
    assert_eq!(state.intermediate_failures, 2);
    assert_eq!(state.finalizations[0].outcome, ExecutionOutcome::Succeeded);
    assert_eq!(provider.released_leases.load(Ordering::SeqCst), 3);
}

#[test]
fn connection_recovery_stays_on_account_when_rotation_is_not_allowed() {
    for required in [true, false] {
        let operation = generate_operation();
        let route_plan = if required {
            plan(&operation)
        } else {
            plan_with_policy(
                &operation,
                AccountSelectionPolicy::new(RotationStrategy::Smart, NonZeroU32::new(2).unwrap())
                    .with_max_account_rotations(0),
            )
        };
        let failure = || Script::Stream {
            account_id: "acct_required",
            items: vec![Err(ProviderError::new(
                ProviderErrorKind::Transport,
                UpstreamSendState::NotSent,
            )
            .with_connection_retry(AttemptTransport::Fallback))],
        };
        let (coordinator, _, provider) = coordinator(vec![
            failure(),
            failure(),
            Script::Stream {
                account_id: "acct_required",
                items: complete_stream(None),
            },
        ]);
        let account = ProviderAccountId::new("acct_required").unwrap();
        let mut session = block_on(coordinator.start(
            model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
            operation,
            route_plan,
            required.then_some(account.clone()),
            None,
            CancellationToken::new(),
        ))
        .unwrap();
        block_on(session.collect_uncommitted()).unwrap();
        let contexts = provider.contexts.lock().unwrap();
        assert_eq!(contexts.len(), 3);
        assert_eq!(contexts[0].required_account(), required.then_some(&account));
        for context in contexts.iter().skip(1) {
            assert_eq!(context.required_account(), Some(&account));
            assert!(!context.excluded_accounts().contains(&account));
        }
    }
}

#[test]
fn connection_recovery_exhaustion_preserves_transport_failure() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let mut scripts: Vec<_> = (0..4)
        .map(|_| Script::Stream {
            account_id: "acct_only",
            items: vec![Err(ProviderError::new(
                ProviderErrorKind::Transport,
                UpstreamSendState::NotSent,
            )
            .with_connection_retry(AttemptTransport::Fallback))],
        })
        .collect();
    scripts.insert(
        2,
        Script::Error(ProviderError::new(
            ProviderErrorKind::NoEligibleAccount,
            UpstreamSendState::NotSent,
        )),
    );
    let (coordinator, store, provider) = coordinator(scripts);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .unwrap();
    let error = block_on(session.collect_uncommitted()).unwrap_err();
    assert!(
        matches!(error, EngineError::Provider(ref error) if error.kind() == ProviderErrorKind::Transport)
    );
    assert_eq!(provider.contexts.lock().unwrap().len(), 5);
    assert_eq!(
        store.state.lock().unwrap().finalizations[0].attempt_count,
        4
    );
    assert_eq!(provider.released_leases.load(Ordering::SeqCst), 4);
}

#[test]
fn connection_recovery_never_replays_sent_or_ambiguous_payloads() {
    for send_state in [UpstreamSendState::Sent, UpstreamSendState::Ambiguous] {
        let operation = generate_operation();
        let route_plan = plan(&operation);
        let (coordinator, store, provider) = coordinator(vec![Script::Stream {
            account_id: "acct_only",
            items: vec![Err(ProviderError::new(
                ProviderErrorKind::Transport,
                send_state,
            )
            .with_connection_retry(AttemptTransport::Fallback))],
        }]);
        let mut session = block_on(coordinator.start(
            model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
            operation,
            route_plan,
            None,
            None,
            CancellationToken::new(),
        ))
        .unwrap();
        assert!(block_on(session.collect_uncommitted()).is_err());
        assert_eq!(provider.contexts.lock().unwrap().len(), 1);
        assert_eq!(store.state.lock().unwrap().intermediate_failures, 0);
    }
}

#[test]
fn connection_backoff_cancellation_releases_account_without_another_attempt() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let (coordinator, _, provider) = coordinator(vec![Script::Stream {
        account_id: "acct_first",
        items: vec![Err(ProviderError::new(
            ProviderErrorKind::Transport,
            UpstreamSendState::NotSent,
        )
        .with_connection_retry(AttemptTransport::Fallback))],
    }]);
    let cancellation = CancellationToken::new();
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        cancellation.clone(),
    ))
    .expect("start execution");
    let mut collection = Box::pin(session.collect_uncommitted());
    assert!(block_on(async { futures::poll!(&mut collection) }).is_pending());
    cancellation.cancel();
    assert!(matches!(block_on(collection), Err(EngineError::Cancelled)));
    assert_eq!(provider.contexts.lock().expect("contexts").len(), 1);
    assert_eq!(provider.released_leases.load(Ordering::SeqCst), 1);
}

#[test]
fn connection_failure_after_a_replay_safe_rejection_keeps_existing_account_rotation() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let (coordinator, _, provider) = coordinator(vec![
        Script::Stream {
            account_id: "acct_first",
            items: vec![Err(ProviderError::new(
                ProviderErrorKind::RateLimited,
                UpstreamSendState::Sent,
            )
            .with_replay_safe())],
        },
        Script::Stream {
            account_id: "acct_second",
            items: vec![Err(ProviderError::new(
                ProviderErrorKind::Transport,
                UpstreamSendState::NotSent,
            )
            .with_connection_retry(AttemptTransport::Fallback))],
        },
        Script::Stream {
            account_id: "acct_other",
            items: complete_stream(None),
        },
    ]);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .unwrap();
    block_on(session.collect_uncommitted()).unwrap();
    let contexts = provider.contexts.lock().unwrap();
    assert_eq!(contexts.len(), 3);
    assert!(contexts[2].required_account().is_none());
    assert!(
        contexts[2]
            .excluded_accounts()
            .contains(&ProviderAccountId::new("acct_second").unwrap())
    );
}

#[test]
fn account_rotation_attempts_stop_at_the_independent_rotation_budget() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let (coordinator, store, provider) = coordinator(vec![
        Script::Stream {
            account_id: "acct_first",
            items: vec![Err(ProviderError::new(
                ProviderErrorKind::Transport,
                UpstreamSendState::Sent,
            )
            .with_pre_delivery_retry())],
        },
        Script::Stream {
            account_id: "acct_second",
            items: vec![Err(ProviderError::new(
                ProviderErrorKind::RateLimited,
                UpstreamSendState::Sent,
            )
            .with_status(429)
            .with_replay_safe())],
        },
        Script::Stream {
            account_id: "acct_other",
            items: vec![Err(ProviderError::new(
                ProviderErrorKind::RateLimited,
                UpstreamSendState::Sent,
            )
            .with_status(429)
            .with_replay_safe())],
        },
        Script::Stream {
            account_id: "acct_tool",
            items: vec![Err(ProviderError::new(
                ProviderErrorKind::RateLimited,
                UpstreamSendState::Sent,
            )
            .with_status(429)
            .with_replay_safe())],
        },
        // 预算内不应触达第 5 个账号，保留成功脚本以暴露超限重放
        Script::Stream {
            account_id: "acct_wrong",
            items: complete_stream(None),
        },
    ]);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .expect("start execution");
    let error = block_on(session.collect_uncommitted())
        .expect_err("rotation budget must stop the fifth account");
    let gateway_core::engine::EngineError::Provider(error) = error else {
        panic!("expected provider error")
    };
    assert_eq!(error.kind(), ProviderErrorKind::RateLimited);
    assert_eq!(error.upstream_status(), Some(429));
    let contexts = provider.contexts.lock().expect("contexts lock");
    assert_eq!(contexts.len(), 4, "the fifth account must not be replayed");
    let state = store.state.lock().expect("store lock");
    assert_eq!(state.attempts.len(), 4);
    assert_eq!(state.intermediate_failures, 3);
    assert_eq!(state.finalizations.len(), 1);
    assert_eq!(state.finalizations[0].outcome, ExecutionOutcome::Failed);
    assert_eq!(state.finalizations[0].attempt_count, 4);
    assert_eq!(state.finalizations[0].upstream_status_code, Some(429));
}

#[test]
fn same_account_retries_do_not_consume_the_account_rotation_budget() {
    // 同账号瞬态退避不消耗换号预算，三轮瞬态预算耗尽后仍允许换号
    // 第四个账号成功完成请求，验证 3 次换号预算未被同账号重试占用
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let mut scripts = (0..4)
        .map(|_| Script::Stream {
            account_id: "acct_first",
            items: vec![Err(transient_rejection())],
        })
        .collect::<Vec<_>>();
    scripts.extend((0..4).map(|_| Script::Stream {
        account_id: "acct_second",
        items: vec![Err(transient_rejection())],
    }));
    scripts.extend((0..4).map(|_| Script::Stream {
        account_id: "acct_other",
        items: vec![Err(transient_rejection())],
    }));
    scripts.push(Script::Stream {
        account_id: "acct_tool",
        items: complete_stream(None),
    });
    let (coordinator, store, provider) = coordinator(scripts);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .expect("start execution");
    block_on(session.collect_uncommitted()).expect("fourth account succeeds");
    block_on(session.commit_downstream(Some(200))).expect("commit");
    let contexts = provider.contexts.lock().expect("contexts lock");
    assert_eq!(contexts.len(), 13);
    let first = ProviderAccountId::new("acct_first").expect("account");
    let second = ProviderAccountId::new("acct_second").expect("account");
    let third = ProviderAccountId::new("acct_other").expect("account");
    // 每个账号的 3 次同账号退避都钉选原账号，只有预算耗尽后的失败换号。
    for context in &contexts[1..4] {
        assert_eq!(context.required_account(), Some(&first));
    }
    for context in &contexts[5..8] {
        assert_eq!(context.required_account(), Some(&second));
    }
    for context in &contexts[9..12] {
        assert_eq!(context.required_account(), Some(&third));
    }
    assert_eq!(contexts[4].required_account(), None);
    assert!(contexts[4].excluded_accounts().contains(&first));
    assert_eq!(contexts[8].required_account(), None);
    assert!(contexts[8].excluded_accounts().contains(&first));
    assert!(contexts[8].excluded_accounts().contains(&second));
    assert_eq!(contexts[12].required_account(), None);
    assert!(contexts[12].excluded_accounts().contains(&first));
    assert!(contexts[12].excluded_accounts().contains(&second));
    assert!(contexts[12].excluded_accounts().contains(&third));
    assert_eq!(
        store.state.lock().expect("store").finalizations[0].attempt_count,
        13
    );
}

#[test]
fn continuation_replay_rotation_stops_at_the_account_rotation_budget() {
    // 原生续接转为完整重放后，排除账号仍消耗同一份换号预算
    let Operation::Generate(generate) = generate_operation() else {
        panic!("generate operation");
    };
    let mut payload = Map::new();
    payload.insert("transcript".to_owned(), Value::Array(Vec::new()));
    let operation = Operation::Generate(generate.with_provider_session_state(
        ProviderSessionState::new("openai", payload).expect("provider session state"),
    ));
    let route_plan = plan(&operation);
    let (coordinator, _, provider) = coordinator(vec![
        Script::Stream {
            account_id: "acct_one",
            items: vec![
                Ok(GatewayEvent::Started(ResponseMeta::new(
                    "response-native",
                    "gpt-5",
                ))),
                Err(
                    ProviderError::new(ProviderErrorKind::Unavailable, UpstreamSendState::Sent)
                        .with_continuation_failure(ContinuationFailure::HistoryUnavailable)
                        .with_continuation_recovery_disposition(
                            ContinuationRecoveryDisposition::ProviderReplayAllowed,
                        )
                        .with_replay_safe(),
                ),
            ],
        },
        Script::Stream {
            account_id: "acct_two",
            items: vec![Err(ProviderError::new(
                ProviderErrorKind::Transport,
                UpstreamSendState::NotSent,
            )
            .with_replay_safe())],
        },
        Script::Stream {
            account_id: "acct_tool",
            items: vec![Err(ProviderError::new(
                ProviderErrorKind::RateLimited,
                UpstreamSendState::Sent,
            )
            .with_status(429)
            .with_replay_safe())],
        },
        Script::Stream {
            account_id: "acct_other",
            items: vec![Err(ProviderError::new(
                ProviderErrorKind::RateLimited,
                UpstreamSendState::Sent,
            )
            .with_status(429)
            .with_replay_safe())],
        },
        Script::Stream {
            account_id: "acct_wrong",
            items: complete_stream(None),
        },
    ]);
    let continuation = NativeContinuationPin::new(
        PreviousResponseId::new("previous-secret-id"),
        PreviousResponseId::new("provider-native-id"),
        ClientApiKeyId::new("key_client_1").expect("client key"),
        ProviderKind::new("openai").expect("provider"),
        ProviderAccountId::new("acct_one").expect("account"),
    );
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        Some(ContinuationBinding::Pinned(continuation)),
        CancellationToken::new(),
    ))
    .expect("start execution");
    let error = block_on(session.collect_uncommitted())
        .expect_err("rotation budget must stop continuation replay");
    let gateway_core::engine::EngineError::Provider(error) = error else {
        panic!("expected provider error")
    };
    assert_eq!(error.kind(), ProviderErrorKind::RateLimited);
    let contexts = provider.contexts.lock().expect("contexts lock");
    assert_eq!(contexts.len(), 4, "the fifth account must not be replayed");
    assert_eq!(
        contexts[2].continuation_attempt(),
        ContinuationAttempt::ReplayAny
    );
    assert_eq!(
        contexts[3].continuation_attempt(),
        ContinuationAttempt::ReplayAny
    );
}

#[test]
fn provider_candidate_advance_stops_at_the_account_rotation_budget() {
    // OpenAI 耗尽换号预算后，空选路应保留最后一次上游错误并阻止切换到 xAI
    let operation = generate_operation();
    let route_plan = dual_provider_plan(&operation);
    let store = Arc::new(FakeStore::default());
    let openai = Arc::new(ScriptedProvider::new(vec![
        Script::Stream {
            account_id: "acct_openai_first",
            items: vec![Err(ProviderError::new(
                ProviderErrorKind::Transport,
                UpstreamSendState::NotSent,
            )
            .with_replay_safe())],
        },
        Script::Stream {
            account_id: "acct_openai_second",
            items: vec![Err(ProviderError::new(
                ProviderErrorKind::Transport,
                UpstreamSendState::NotSent,
            )
            .with_replay_safe())],
        },
        Script::Stream {
            account_id: "acct_openai_third",
            items: vec![Err(ProviderError::new(
                ProviderErrorKind::Transport,
                UpstreamSendState::NotSent,
            )
            .with_replay_safe())],
        },
        Script::Stream {
            account_id: "acct_openai_fourth",
            items: vec![Err(ProviderError::new(
                ProviderErrorKind::UpstreamCapacityUnavailable,
                UpstreamSendState::NotSent,
            )
            .with_replay_safe()
            .with_transient_retry(
                Duration::ZERO,
                Duration::ZERO,
                Duration::ZERO,
                TransientRetryPolicy::RetryThenRotateAccount,
            ))],
        },
        Script::Error(ProviderError::new(
            ProviderErrorKind::NoEligibleAccount,
            UpstreamSendState::NotSent,
        )),
    ]));
    let xai = Arc::new(ScriptedProvider::named(
        "xai",
        vec![Script::Stream {
            account_id: "acct_xai_first",
            items: complete_stream(None),
        }],
    ));
    let mut registry = ProviderRegistry::builder();
    registry.register(openai.clone()).expect("register openai");
    registry.register(xai.clone()).expect("register xai");
    let engine = GatewayEngine::new(store.clone(), registry.build());
    let coordinator = AttemptCoordinator::new(engine);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .expect("start execution");
    let error = block_on(session.collect_uncommitted())
        .expect_err("candidate advance must stop at the rotation budget");
    let gateway_core::engine::EngineError::Provider(error) = error else {
        panic!("expected provider error")
    };
    assert_eq!(error.kind(), ProviderErrorKind::UpstreamCapacityUnavailable);
    assert_eq!(
        openai.contexts.lock().expect("contexts lock").len(),
        5,
        "the fourth stream failure and the empty selection still run"
    );
    assert!(
        xai.contexts.lock().expect("contexts lock").is_empty(),
        "the rotation budget must block the provider candidate advance"
    );
    let state = store.state.lock().expect("store lock");
    assert_eq!(state.attempts.len(), 4);
    assert_eq!(state.finalizations.len(), 1);
    assert_eq!(state.finalizations[0].attempt_count, 4);
}

#[test]
fn retry_updates_request_identity_only_when_the_next_provider_opens_a_valid_stream() {
    for succeeds in [false, true] {
        let operation = generate_operation();
        let route = dual_provider_plan(&operation);
        let no_account = || {
            Script::Error(ProviderError::new(
                ProviderErrorKind::NoEligibleAccount,
                UpstreamSendState::NotSent,
            ))
        };
        let openai = ScriptedProvider::new(vec![
            Script::ObservedStream {
                account_id: "acct_openai_first",
                items: vec![Err(ProviderError::new(
                    ProviderErrorKind::Transport,
                    UpstreamSendState::NotSent,
                )
                .with_replay_safe())],
            },
            no_account(),
        ]);
        let fallback = if succeeds {
            Script::Stream {
                account_id: "acct_xai_first",
                items: complete_stream(None),
            }
        } else {
            no_account()
        };
        let xai = Arc::new(ScriptedProvider::named("xai", vec![fallback]));
        let mut registry = ProviderRegistry::builder();
        registry.register(Arc::new(openai)).unwrap();
        registry.register(xai.clone()).unwrap();
        let store = Arc::new(FakeStore::default());
        let coordinator =
            AttemptCoordinator::new(GatewayEngine::new(store.clone(), registry.build()));
        let mut session = block_on(coordinator.start(
            model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
            operation,
            route,
            None,
            None,
            CancellationToken::new(),
        ))
        .unwrap();
        let result = block_on(session.collect_uncommitted());
        let expected = if succeeds {
            result.unwrap();
            block_on(session.commit_downstream(Some(200))).unwrap();
            "xai"
        } else {
            assert!(matches!(result, Err(EngineError::Provider(error))
                if error.kind() == ProviderErrorKind::Transport));
            "openai"
        };
        assert_eq!(xai.contexts.lock().unwrap().len(), 1);
        let state = store.state.lock().unwrap();
        assert_eq!(state.attempts.len(), 1 + usize::from(succeeds));
        assert_eq!(state.attempts[0].provider_kind.as_str(), "openai");
        assert_eq!(state.attempts[0].upstream_transport, "websocket");
        let last = state.attempts.last().unwrap();
        assert_eq!(last.provider_kind.as_str(), expected);
        assert_eq!(last.provider_origin, ProviderOrigin::Builtin);
        assert_eq!(last.provider_operation.as_deref(), Some("generate"));
        let finalization = &state.finalizations[0];
        assert_eq!(
            finalization.provider,
            Some(builtin_identity(expected, "generate"))
        );
        assert_eq!(finalization.provider_account_ref, last.provider_account_ref);
        assert_eq!(finalization.upstream_model_id, last.upstream_model_id);
        assert_eq!(
            finalization.upstream_transport.as_deref(),
            Some(if succeeds { "http_sse" } else { "websocket" })
        );
    }
}

#[test]
fn prepare_fallback_requires_an_unsent_request_and_a_permitted_failure() {
    use ProviderErrorKind::{
        NoEligibleAccount, ProviderInfrastructureUnavailable, SessionPolicyRestricted,
    };
    use UpstreamSendState::{Ambiguous, NotSent, Sent};

    for (kind, send, prohibited, fallback) in [
        (NoEligibleAccount, NotSent, false, true),
        (NoEligibleAccount, NotSent, true, false),
        (NoEligibleAccount, Sent, false, false),
        (NoEligibleAccount, Ambiguous, false, false),
        (ProviderInfrastructureUnavailable, NotSent, false, true),
        (ProviderInfrastructureUnavailable, Ambiguous, false, false),
        (SessionPolicyRestricted, NotSent, false, false),
        (SessionPolicyRestricted, NotSent, true, false),
    ] {
        let operation = generate_operation();
        let route_plan = dual_provider_plan(&operation);
        let mut error = ProviderError::new(kind, send);
        if prohibited {
            error = error.with_retry_prohibited();
        }
        let openai = Arc::new(ScriptedProvider::new(vec![Script::Error(error)]));
        let xai = Arc::new(ScriptedProvider::named(
            "xai",
            vec![Script::Stream {
                account_id: "acct_xai_first",
                items: complete_stream(None),
            }],
        ));
        let mut registry = ProviderRegistry::builder();
        registry.register(openai.clone()).unwrap();
        registry.register(xai.clone()).unwrap();
        let coordinator = AttemptCoordinator::new(GatewayEngine::new(
            Arc::new(FakeStore::default()),
            registry.build(),
        ));
        let mut session = block_on(coordinator.start(
            model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
            operation,
            route_plan,
            None,
            None,
            CancellationToken::new(),
        ))
        .unwrap();
        let result = block_on(session.collect_uncommitted());
        if fallback {
            result.expect("next provider succeeds");
            block_on(session.commit_downstream(Some(200))).unwrap();
        } else {
            assert!(matches!(result, Err(EngineError::Provider(error))
                if error.kind() == kind && error.send_state() == send));
        }
        assert_eq!(openai.contexts.lock().unwrap().len(), 1);
        assert_eq!(xai.contexts.lock().unwrap().len(), usize::from(fallback));
    }
}

#[test]
fn configured_rotation_budget_limits_actual_account_changes() {
    for budget in [0, 1, 31] {
        let operation = generate_operation();
        let route_plan = plan_with_policy(
            &operation,
            AccountSelectionPolicy::new(RotationStrategy::Smart, NonZeroU32::new(2).unwrap())
                .with_max_account_rotations(budget)
                .with_session_affinity_ttl(Duration::from_secs(168 * 3600)),
        );
        let (coordinator, store, provider) = coordinator(
            ROTATION_TEST_ACCOUNTS
                .iter()
                .map(|id| Script::Stream {
                    account_id: id,
                    items: vec![Err(ProviderError::new(
                        ProviderErrorKind::RateLimited,
                        UpstreamSendState::Sent,
                    )
                    .with_status(429)
                    .with_replay_safe())],
                })
                .collect(),
        );
        let mut session = block_on(coordinator.start(
            model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
            operation,
            route_plan,
            None,
            None,
            CancellationToken::new(),
        ))
        .unwrap();
        assert!(block_on(session.collect_uncommitted()).is_err());
        let contexts = provider.contexts.lock().unwrap();
        assert_eq!(contexts.len(), (budget + 1) as usize);
        assert!(contexts.iter().all(|context| {
            context.account_selection_policy().max_account_rotations() == budget
                && context.account_selection_policy().session_affinity_ttl()
                    == Duration::from_secs(168 * 3600)
        }));
        let state = store.state.lock().unwrap();
        let trace: Value = serde_json::from_str(
            state.finalizations[0]
                .diagnostic_trace_json
                .as_deref()
                .unwrap(),
        )
        .unwrap();
        let routed = trace["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|event| event["stage"] == "request.routed")
            .unwrap();
        assert_eq!(
            routed["data"]["accountPolicy"]["maxAccountRotations"],
            budget
        );
        assert_eq!(
            routed["data"]["accountPolicy"]["sessionAffinityTtlMs"],
            168 * 3600 * 1000_u64
        );
        drop(state);
        assert_eq!(
            store.state.lock().unwrap().finalizations[0].attempt_count,
            budget + 1
        );
    }
}

#[test]
fn eligibility_changes_do_not_consume_or_reset_the_failure_rotation_budget() {
    let operation = generate_operation();
    let route_plan = plan_with_policy(
        &operation,
        AccountSelectionPolicy::new(RotationStrategy::Smart, NonZeroU32::MIN)
            .with_max_account_rotations(1),
    );
    let rejected = |kind| ProviderError::new(kind, UpstreamSendState::Sent).with_replay_safe();
    let failures = [
        rejected(ProviderErrorKind::QuotaExhausted),
        rejected(ProviderErrorKind::RateLimited),
        rejected(ProviderErrorKind::Unsupported).with_account_model_unsupported(),
        rejected(ProviderErrorKind::QuotaExhausted),
        rejected(ProviderErrorKind::RateLimited),
    ];
    let scripts = ROTATION_TEST_ACCOUNTS
        .into_iter()
        .zip(failures)
        .map(|(account_id, error)| Script::Stream {
            account_id,
            items: vec![Err(error)],
        })
        .collect();
    let (coordinator, _, provider) = coordinator(scripts);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .unwrap();
    assert!(matches!(block_on(session.collect_uncommitted()),
        Err(EngineError::Provider(error)) if error.kind() == ProviderErrorKind::RateLimited));
    let contexts = provider.contexts.lock().unwrap();
    assert_eq!(contexts.len(), 5);
    for (index, context) in contexts.iter().enumerate() {
        assert_eq!(context.excluded_accounts().len(), index);
    }
}

#[test]
fn quota_exhaustion_still_obeys_the_total_routing_limit() {
    let operation = generate_operation();
    let route_plan = plan_with_policy(
        &operation,
        AccountSelectionPolicy::new(RotationStrategy::Smart, NonZeroU32::MIN)
            .with_max_account_rotations(0),
    );
    let scripts = ROTATION_TEST_ACCOUNTS
        .into_iter()
        .map(|account_id| Script::Stream {
            account_id,
            items: vec![Err(ProviderError::new(
                ProviderErrorKind::QuotaExhausted,
                UpstreamSendState::Sent,
            )
            .with_replay_safe())],
        })
        .collect();
    let (coordinator, _, provider) = coordinator(scripts);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .unwrap();
    assert!(matches!(block_on(session.collect_uncommitted()),
        Err(EngineError::Provider(error)) if error.kind() == ProviderErrorKind::QuotaExhausted));
    assert_eq!(provider.contexts.lock().unwrap().len(), 32);
}

#[test]
fn larger_rotation_budget_reaches_a_healthy_account_after_four_failures() {
    let operation = generate_operation();
    let route_plan = plan_with_policy(
        &operation,
        AccountSelectionPolicy::new(RotationStrategy::Smart, NonZeroU32::new(2).unwrap())
            .with_max_account_rotations(4),
    );
    let mut scripts = ROTATION_TEST_ACCOUNTS[..4]
        .iter()
        .map(|id| Script::Stream {
            account_id: id,
            items: vec![Err(ProviderError::new(
                ProviderErrorKind::RateLimited,
                UpstreamSendState::Sent,
            )
            .with_replay_safe())],
        })
        .collect::<Vec<_>>();
    scripts.push(Script::Stream {
        account_id: ROTATION_TEST_ACCOUNTS[4],
        items: complete_stream(None),
    });
    let (coordinator, _, provider) = coordinator(scripts);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .unwrap();
    block_on(session.collect_uncommitted()).unwrap();
    assert_eq!(provider.contexts.lock().unwrap().len(), 5);
}

#[test]
fn zero_rotation_budget_still_allows_retrying_the_same_account() {
    let operation = generate_operation();
    let route_plan = plan_with_policy(
        &operation,
        AccountSelectionPolicy::new(RotationStrategy::Smart, NonZeroU32::new(2).unwrap())
            .with_max_account_rotations(0),
    );
    let (coordinator, _, provider) = coordinator(vec![
        Script::Stream {
            account_id: "acct_first",
            items: vec![Err(transient_rejection())],
        },
        Script::Stream {
            account_id: "acct_first",
            items: complete_stream(None),
        },
    ]);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .unwrap();
    block_on(session.collect_uncommitted()).unwrap();
    let contexts = provider.contexts.lock().unwrap();
    assert_eq!(contexts.len(), 2);
    assert_eq!(
        contexts[1].required_account(),
        Some(&ProviderAccountId::new("acct_first").unwrap())
    );
}

#[test]
fn transport_keepalive_preserves_pre_output_recovery_and_first_business_commit() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let (coordinator, store, provider) = coordinator(vec![
        Script::Stream {
            account_id: "acct_first",
            items: vec![Err(transient_rejection())],
        },
        Script::Stream {
            account_id: "acct_first",
            items: complete_stream(None),
        },
    ]);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .expect("session");
    let transport = session.response_commit();
    transport.record(Some(200));
    let first_commit = transport.committed_at();
    let event = block_on(session.next_event())
        .expect("recovery")
        .expect("event");
    assert_eq!(
        event.commit_requirement(),
        CommitRequirement::CommitBeforeDelivery
    );
    block_on(session.commit_downstream(Some(200))).expect("business commit");
    while block_on(session.next_event())
        .expect("remaining stream")
        .is_some()
    {}
    assert_eq!(transport.committed_at(), first_commit);
    assert_eq!(provider.contexts.lock().unwrap().len(), 2);
    let state = store.state.lock().unwrap();
    assert_eq!(state.finalizations.len(), 1);
    assert_eq!(state.finalizations[0].outcome, ExecutionOutcome::Succeeded);
    assert_eq!(state.finalizations[0].client_status_code, Some(200));
    assert!(state.finalizations[0].committed);
}

#[test]
fn atomic_http_failure_uses_wire_only_after_downstream_data_or_keepalive() {
    for (prelude, keepalive) in [(false, false), (true, false), (false, true)] {
        let operation = generate_operation();
        let route_plan = plan(&operation);
        let detail = json!({"code":"invalid_value", "message":"Invalid input."});
        let wire = json!({"type":"error","status":400,"error":detail});
        let mut items = Vec::new();
        if prelude {
            items.push(Ok(ProviderEvent::canonical(GatewayEvent::Started(
                ResponseMeta::new("response-1", "gpt-5"),
            ))
            .with_replayable_prelude()));
        }
        items.push(Err(ProviderError::new(
            ProviderErrorKind::InvalidRequest,
            UpstreamSendState::Sent,
        )
        .with_status(400)
        .with_client_visible_upstream_response(ClientVisibleUpstreamResponse::new(
            400,
            Some(b"application/json".to_vec()),
            Bytes::from(json!({"error":detail}).to_string()),
        ))
        .with_atomic_client_events(vec![ProviderEvent::wire(
            ProtocolWireEvent::json("openai", Some("error".into()), wire.clone()).unwrap(),
        )])));
        let (coordinator, store, _) = coordinator(vec![Script::ObservedStream {
            account_id: "acct_first",
            items,
        }]);
        let mut session = block_on(coordinator.start(
            model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
            operation,
            route_plan,
            None,
            None,
            CancellationToken::new(),
        ))
        .unwrap();
        let transport = session.response_commit();
        if prelude {
            block_on(session.next_event()).unwrap().unwrap();
            block_on(session.commit_downstream(Some(200))).unwrap();
        }
        if keepalive {
            assert!(transport.record(Some(200)));
        }
        if prelude || keepalive {
            let batch = block_on(session.next_event()).unwrap().unwrap();
            let events = batch.into_provider_events();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].wire_event().unwrap().data(), &wire);
            if keepalive {
                block_on(session.commit_downstream(Some(200))).unwrap();
            }
        }
        let EngineError::Provider(error) = block_on(session.next_event()).unwrap_err() else {
            panic!("expected the upstream bad request");
        };
        assert_eq!(
            error.client_visible_upstream_response().unwrap().status(),
            400
        );
        assert!(session.is_finalized());
        assert_eq!(transport.record(Some(200)), prelude || keepalive);
        let state = store.state.lock().unwrap();
        assert_eq!(state.attempts.len(), 1);
        assert_eq!(state.finalizations.len(), 1);
        assert_eq!(state.finalizations[0].committed, prelude || keepalive);
        assert_eq!(state.finalizations[0].upstream_status_code, Some(400));
    }
}

#[test]
fn transport_keepalive_records_late_failure_as_incomplete_http_200() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let (coordinator, store, _) = coordinator(vec![Script::Stream {
        account_id: "acct_first",
        items: vec![Err(ProviderError::new(
            ProviderErrorKind::Timeout,
            UpstreamSendState::Sent,
        )
        .with_status(504))],
    }]);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .expect("session");
    session.response_commit().record(Some(200));
    block_on(session.next_event()).expect_err("upstream failure");
    block_on(session.record_client_status(504))
        .expect("late logical status cannot replace HTTP 200");
    let state = store.state.lock().unwrap();
    assert_eq!(state.finalizations.len(), 1);
    assert_eq!(state.finalizations[0].outcome, ExecutionOutcome::Incomplete);
    assert_eq!(state.finalizations[0].client_status_code, Some(200));
    assert_eq!(state.finalizations[0].upstream_status_code, Some(504));
    assert!(state.finalizations[0].committed);
    assert!(state.recorded_statuses.is_empty());
}

#[test]
fn transport_keepalive_cancellation_retains_commit_without_inventing_a_send() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let (coordinator, store, provider) = coordinator(Vec::new());
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .expect("session");
    session.response_commit().record(Some(200));
    block_on(session.cancel_and_finalize()).expect("cancel");
    assert!(provider.contexts.lock().unwrap().is_empty());
    let state = store.state.lock().unwrap();
    assert_eq!(state.finalizations.len(), 1);
    assert_eq!(state.finalizations[0].outcome, ExecutionOutcome::Cancelled);
    assert_eq!(state.finalizations[0].client_status_code, Some(200));
    assert_eq!(
        state.finalizations[0].send_state,
        UpstreamSendState::NotSent
    );
    assert!(state.finalizations[0].committed);
}

#[test]
fn transport_keepalive_cannot_change_an_already_finalized_failure_to_http_200() {
    let operation = generate_operation();
    let route_plan = plan(&operation);
    let (coordinator, store, _) = coordinator(vec![Script::Stream {
        account_id: "acct_first",
        items: vec![Err(ProviderError::new(
            ProviderErrorKind::Timeout,
            UpstreamSendState::Sent,
        )
        .with_status(504))],
    }]);
    let mut session = block_on(coordinator.start(
        model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
        operation,
        route_plan,
        None,
        None,
        CancellationToken::new(),
    ))
    .unwrap();
    let transport = session.response_commit();
    block_on(session.next_event()).expect_err("original failure");
    assert!(!transport.record(Some(200)));
    assert!(transport.committed_at().is_none());
    block_on(session.record_client_status(504)).unwrap();
    let state = store.state.lock().unwrap();
    assert_eq!(state.finalizations[0].outcome, ExecutionOutcome::Failed);
    assert!(!state.finalizations[0].committed);
    assert_eq!(state.recorded_statuses, vec![504]);
}

#[test]
fn lease_cancellation_is_preserved_in_the_single_request_terminal() {
    use gateway_core::lifecycle::{CancellationReason, LeaseFailure, RequestLeaseKind};
    block_on(async {
        let operation = generate_operation();
        let (coordinator, store, _) = coordinator(vec![Script::Pending]);
        let cancellation = CancellationToken::new();
        let mut session = coordinator
            .start(
                model_request(&operation, SystemTime::now() + Duration::from_secs(30)),
                operation.clone(),
                plan(&operation),
                None,
                None,
                cancellation.clone(),
            )
            .await
            .unwrap();
        let reason = CancellationReason::Lease {
            kind: RequestLeaseKind::ClientAdmission,
            failure: LeaseFailure::RenewalTimedOut,
        };
        let mut next = Box::pin(session.next_event());
        assert!(futures::poll!(next.as_mut()).is_pending());
        cancellation.cancel_with_reason(reason);
        assert!(matches!(next.await, Err(EngineError::Cancelled)));
        session.cancel_and_finalize().await.unwrap();
        let state = store.state.lock().unwrap();
        assert_eq!(state.finalizations.len(), 1);
        assert_eq!(state.finalizations[0].outcome, ExecutionOutcome::Cancelled);
        assert_eq!(
            state.finalizations[0].error_message.as_deref(),
            Some(reason.message())
        );
    });
}

#[test]
fn error_protection_tracks_real_retry_attempts_and_skips_diagnostic_runs() {
    use super::account_protection::{Feedback, policy};
    for diagnostic in [false, true] {
        let operation = generate_operation();
        let route_plan = plan_with_settings(
            &operation,
            AccountSelectionPolicy::new(RotationStrategy::Smart, NonZeroU32::new(1).unwrap()),
            Default::default(),
            FastMode::Default,
            BTreeMap::new(),
            |settings| settings.with_account_error_protection(policy().as_ref().clone()),
        );
        let feedback = Arc::new(Feedback::default());
        let failure = ProviderError::new(ProviderErrorKind::Unavailable, UpstreamSendState::Sent)
            .with_replay_safe()
            .with_upstream_failure_fields(gateway_core::upstream::UpstreamFailureFields {
                status: None,
                code: Some("invalid_prompt".into()),
                error_type: None,
                message: None,
            });
        let provider = Arc::new(ScriptedProvider::new(vec![
            Script::ProtectedStream {
                account_id: "acct_first",
                items: vec![Err(failure)],
            },
            Script::ProtectedStream {
                account_id: "acct_second",
                items: complete_stream(None),
            },
        ]));
        let mut registry = ProviderRegistry::builder();
        registry.register(provider.clone()).unwrap();
        let coordinator = AttemptCoordinator::new(
            GatewayEngine::new(Arc::new(FakeStore::default()), registry.build())
                .with_account_error_protection(feedback.clone()),
        );
        let request = model_request(&operation, SystemTime::now() + Duration::from_secs(30));
        let mut session = block_on(async {
            if diagnostic {
                coordinator
                    .start_diagnostic(
                        request,
                        operation,
                        route_plan,
                        AccountProbeTarget::ConnectionTest(
                            ProviderAccountId::new("acct_first").unwrap(),
                        ),
                        None,
                        CancellationToken::new(),
                    )
                    .await
            } else {
                coordinator
                    .start(
                        request,
                        operation,
                        route_plan,
                        None,
                        None,
                        CancellationToken::new(),
                    )
                    .await
            }
        })
        .unwrap();
        if diagnostic {
            assert!(block_on(session.next_event()).is_err());
            assert_eq!(feedback.begin.load(Ordering::SeqCst), 0);
        } else {
            block_on(session.collect_uncommitted()).unwrap();
            assert_eq!(feedback.begin.load(Ordering::SeqCst), 2);
            assert_eq!(feedback.failures.lock().unwrap().len(), 1);
            assert_eq!(feedback.successes.load(Ordering::SeqCst), 1);
            let observed = feedback.failures.lock().unwrap();
            assert_eq!(observed[0].0.account_id.as_str(), "acct_first");
        }
        drop(session);
        assert_eq!(
            provider.released_leases.load(Ordering::SeqCst),
            if diagnostic { 1 } else { 2 }
        );
    }
}
