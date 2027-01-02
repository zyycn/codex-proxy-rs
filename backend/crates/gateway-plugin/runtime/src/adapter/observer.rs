//! 编译插件观察订阅，投影请求事实并调度有界事件通知

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use bytes::Bytes;
use gateway_admin::model::{
    AdminError,
    plugins::instances::{PluginCapabilityBinding, PluginFailurePolicy},
    problem::RuntimeError,
};
use gateway_core::{
    engine::extensions::ExtensionCallScope,
    engine::observation::{
        RequestObservation, RequestObservationOutcome, RequestObserverPlan,
        WebSocketResponseObservation,
    },
    event::ProtocolWireEvent,
    metering::{CostEstimateStatus, CostSource},
    routing::extensions::ExtensionSetReference,
    upstream::UpstreamSendState,
};
use gateway_plugin_sdk::{
    SendState, Stage,
    call::observation::{
        Event, EventKind, RequestCompleted, RequestCost, RequestCostSource, RequestCostStatus,
        RequestFailure, RequestMoney, RequestOutcome, RequestTerminal, RequestTimings,
        RequestUsage, WebSocketResponse,
    },
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};

use crate::{RpcSession, adapter::scope::BindingScope};

#[derive(Clone)]
pub(crate) struct ObserverEntry {
    order: i32,
    plugin_id: String,
    instance_id: String,
    session: Arc<RpcSession>,
    callbacks: Arc<crate::callback::PluginCallbacks>,
    completed: Option<BindingScope>,
    websocket: Option<BindingScope>,
}

impl ObserverEntry {
    fn matches_completed(&self, observation: &RequestObservation) -> bool {
        self.completed.as_ref().is_some_and(|scope| {
            !observation.suppresses_plugin(&self.instance_id)
                && scope.matches_observation(observation)
        })
    }
}

async fn observe(
    entries: &[ObserverEntry],
    matched: impl Iterator<Item = usize>,
    event: &Event,
    mut payload: Bytes,
    extensions: &ExtensionCallScope,
) {
    let request_id = event.request_id();
    let Ok(mut params) = serde_json::to_value(event) else {
        tracing::warn!(request_id, "插件观察事件编码失败");
        return;
    };
    let request = crate::adapter::request_context(extensions.request());
    let mut matched = matched.peekable();
    while let Some(index) = matched.next() {
        let entry = &entries[index];
        let mut context = entry
            .session
            .context(Stage::Observation, entry.session.budget(Stage::Observation));
        context.request = request.clone();
        context.request_id = Some(request_id.to_owned());
        let Ok(_scope) = entry
            .callbacks
            .prepare_extensions(&context, extensions.clone())
        else {
            continue;
        };
        // RPC 独占参数，单订阅或最后一项直接接收本批投影
        let (params, payload) = if matched.peek().is_some() {
            (params.clone(), payload.clone())
        } else {
            (params.take(), std::mem::take(&mut payload))
        };
        if let Err(error) = entry
            .session
            .call(
                gateway_plugin_sdk::client::methods::OBSERVE.name(),
                context,
                params,
                payload,
            )
            .await
        {
            tracing::warn!(plugin_id = entry.plugin_id, instance_id = entry.instance_id, request_id, %error, "插件观察失败")
        }
    }
}

pub(crate) struct CompiledBindings {
    order: i32,
    completed: Option<BindingScope>,
    websocket: Option<BindingScope>,
}

pub(crate) fn bind(
    subscriptions: &mut Option<CompiledBindings>,
    binding: &PluginCapabilityBinding,
) -> Result<(), AdminError> {
    if binding.failure_policy != PluginFailurePolicy::Observe {
        return Err(RuntimeError::InvalidObserverBinding.into());
    }
    let compiled = subscriptions.get_or_insert_with(|| CompiledBindings {
        order: binding.order,
        completed: None,
        websocket: None,
    });
    if compiled.order != binding.order {
        return Err(RuntimeError::InconsistentObserverOrder.into());
    }
    let event = binding.event.as_ref().and_then(|event| {
        serde_json::from_value::<EventKind>(serde_json::Value::String(event.clone())).ok()
    });
    let target = match event {
        Some(EventKind::RequestCompleted) => &mut compiled.completed,
        Some(EventKind::WebSocketResponse) => &mut compiled.websocket,
        None => return Err(RuntimeError::InvalidObserverEvent.into()),
    };
    if target.replace(BindingScope::compile(binding)?).is_some() {
        return Err(RuntimeError::DuplicateObserverEvent.into());
    }
    Ok(())
}

impl CompiledBindings {
    pub(crate) fn into_entry(
        self,
        plugin_id: &str,
        instance_id: &str,
        session: Arc<RpcSession>,
        callbacks: Arc<crate::callback::PluginCallbacks>,
    ) -> ObserverEntry {
        ObserverEntry {
            order: self.order,
            plugin_id: plugin_id.to_owned(),
            instance_id: instance_id.to_owned(),
            session,
            callbacks,
            completed: self.completed,
            websocket: self.websocket,
        }
    }
}

pub(crate) struct PluginObserverPlan {
    entries: Arc<[ObserverEntry]>,
    websocket_indexes: Box<[usize]>,
    slots: Arc<Semaphore>,
    websocket_worker_slots: Arc<Semaphore>,
    websocket_payload_slots: Arc<Semaphore>,
    websocket_queues: Arc<Mutex<BTreeMap<String, mpsc::Sender<QueuedWebSocketObservation>>>>,
    websocket_queue_capacity: usize,
    maximum_observer_queue_bytes: usize,
    websocket_dropped_total: AtomicU64,
}

struct QueuedWebSocketObservation {
    event: Event,
    extensions: ExtensionCallScope,
    payload: Bytes,
    first: usize,
    remaining: Vec<usize>,
    _payload_slot: OwnedSemaphorePermit,
}

impl PluginObserverPlan {
    pub(crate) fn compile(
        mut entries: Vec<ObserverEntry>,
        maximum_calls: usize,
        maximum_observer_queue_bytes: usize,
    ) -> Option<Arc<Self>> {
        if entries.is_empty() {
            return None;
        }
        entries.sort_by(|left, right| {
            (left.order, &left.plugin_id, &left.instance_id).cmp(&(
                right.order,
                &right.plugin_id,
                &right.instance_id,
            ))
        });
        let websocket_indexes = entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| entry.websocket.as_ref().map(|_| index))
            .collect();
        Some(Arc::new(Self {
            websocket_indexes,
            entries: entries.into(),
            slots: Arc::new(Semaphore::new(maximum_calls)),
            websocket_worker_slots: Arc::new(Semaphore::new(maximum_calls)),
            websocket_payload_slots: Arc::new(Semaphore::new(maximum_observer_queue_bytes)),
            websocket_queues: Arc::new(Mutex::new(BTreeMap::new())),
            websocket_queue_capacity: maximum_calls.clamp(1, 256),
            maximum_observer_queue_bytes,
            websocket_dropped_total: AtomicU64::new(0),
        }))
    }

    fn record_websocket_drop(
        &self,
        generation: &ExtensionSetReference,
        observation: &WebSocketResponseObservation<'_>,
        reason: &'static str,
        payload_bytes: Option<usize>,
    ) {
        let dropped_total = self.websocket_dropped_total.fetch_add(1, Ordering::Relaxed) + 1;
        // 持续过载时仍统计每一次丢弃，按指数间隔告警
        if dropped_total.is_power_of_two() {
            tracing::warn!(
                event = "plugin.observer.websocket.dropped",
                reason,
                generation_id = generation.id().as_str(),
                config_revision = observation.config_revision().get(),
                sequence = observation.sequence(),
                payload_bytes,
                maximum_queue_bytes = self.maximum_observer_queue_bytes,
                maximum_queue_events = self.websocket_queue_capacity,
                dropped_total,
                "插件 WebSocket 响应观察已丢弃"
            );
        }
    }

    fn close_websocket_queue(&self, request_id: &str) {
        self.websocket_queues
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(request_id);
    }
}

impl RequestObserverPlan for PluginObserverPlan {
    fn dispatch_websocket_response(
        &self,
        generation: &ExtensionSetReference,
        observation: WebSocketResponseObservation<'_>,
    ) {
        let mut matched = self.websocket_indexes.iter().copied().filter(|&index| {
            let entry = &self.entries[index];
            !observation.suppresses_plugin(&entry.instance_id)
                && entry
                    .websocket
                    .as_ref()
                    .is_some_and(|scope| scope.matches_websocket_observation(&observation))
        });
        let Some(first) = matched.next() else {
            return;
        };
        let payload = match websocket_payload(observation.wire(), self.maximum_observer_queue_bytes)
        {
            Ok(payload) => payload,
            Err(error) => {
                let reason = if error.io_error_kind() == Some(std::io::ErrorKind::FileTooLarge) {
                    "payload_too_large"
                } else {
                    "encoding_failed"
                };
                self.record_websocket_drop(generation, &observation, reason, None);
                return;
            }
        };
        let payload_bytes = payload.len();
        let record_drop = |reason| {
            self.record_websocket_drop(generation, &observation, reason, Some(payload_bytes));
        };
        let payload_permits = match u32::try_from(payload_bytes.max(1)) {
            Ok(bytes) if payload_bytes <= self.maximum_observer_queue_bytes => bytes,
            _ => {
                record_drop("payload_too_large");
                return;
            }
        };
        let Ok(payload_slot) = self
            .websocket_payload_slots
            .clone()
            .try_acquire_many_owned(payload_permits)
        else {
            record_drop("queue_bytes_exhausted");
            return;
        };
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            record_drop("runtime_unavailable");
            return;
        };
        let Some(sender) =
            self.websocket_sender(&handle, observation.request_id().as_str(), generation)
        else {
            record_drop("workers_exhausted");
            return;
        };
        let slot = match sender.try_reserve() {
            Ok(slot) => slot,
            Err(mpsc::error::TrySendError::Full(())) => {
                record_drop("queue_full");
                return;
            }
            Err(mpsc::error::TrySendError::Closed(())) => {
                record_drop("queue_closed");
                return;
            }
        };
        // 获得配额后只保留插件需要的投影，避免排队时同时持有原始事件和序列化正文
        slot.send(QueuedWebSocketObservation {
            event: Event::WebSocketResponse(Box::new(wire_websocket_response(
                &observation,
                payload_bytes != 0,
            ))),
            extensions: observation.extension_scope().clone(),
            payload: payload.into_bytes(),
            first,
            remaining: matched.collect(),
            _payload_slot: payload_slot,
        });
    }

    fn dispatch(&self, generation: ExtensionSetReference, observation: RequestObservation) {
        if !self.websocket_indexes.is_empty() {
            self.close_websocket_queue(observation.request_id().as_str());
        }
        let Some(first) = self
            .entries
            .iter()
            .position(|entry| entry.matches_completed(&observation))
        else {
            return;
        };
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            tracing::warn!(
                request_id = observation.request_id().as_str(),
                "插件终态观察缺少异步运行时，已丢弃"
            );
            return;
        };
        let Ok(slot) = self.slots.clone().try_acquire_owned() else {
            tracing::warn!(
                request_id = observation.request_id().as_str(),
                "插件终态观察并发已满，已丢弃"
            );
            return;
        };
        let entries = Arc::clone(&self.entries);
        handle.spawn(async move {
            let _generation = generation;
            let _slot = slot;
            let event = Event::RequestCompleted(Box::new(wire_observation(&observation)));
            let remaining = (first + 1..entries.len())
                .filter(|&index| entries[index].matches_completed(&observation));
            let matched = std::iter::once(first).chain(remaining);
            observe(
                &entries,
                matched,
                &event,
                Bytes::new(),
                observation.extension_scope(),
            )
            .await;
        });
    }
}

impl PluginObserverPlan {
    fn websocket_sender(
        &self,
        handle: &tokio::runtime::Handle,
        request_id: &str,
        generation: &ExtensionSetReference,
    ) -> Option<mpsc::Sender<QueuedWebSocketObservation>> {
        let mut queues = self
            .websocket_queues
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(sender) = queues.get(request_id) {
            return Some(sender.clone());
        }
        let worker_slot = self
            .websocket_worker_slots
            .clone()
            .try_acquire_owned()
            .ok()?;
        let (sender, receiver) = mpsc::channel(self.websocket_queue_capacity);
        queues.insert(request_id.to_owned(), sender.clone());
        let entries = Arc::clone(&self.entries);
        handle.spawn(dispatch_websocket_queue(
            entries,
            generation.clone(),
            worker_slot,
            receiver,
        ));
        Some(sender)
    }
}

async fn dispatch_websocket_queue(
    entries: Arc<[ObserverEntry]>,
    generation: ExtensionSetReference,
    worker_slot: OwnedSemaphorePermit,
    mut receiver: mpsc::Receiver<QueuedWebSocketObservation>,
) {
    let _generation = generation;
    let _worker_slot = worker_slot;
    while let Some(queued) = receiver.recv().await {
        // 所有订阅共享同一份正文，整批完成后再归还队列字节额度
        let matched = std::iter::once(queued.first).chain(queued.remaining);
        observe(
            &entries,
            matched,
            &queued.event,
            queued.payload,
            &queued.extensions,
        )
        .await;
    }
}

fn wire_websocket_response(
    observation: &WebSocketResponseObservation<'_>,
    include_payload: bool,
) -> WebSocketResponse {
    WebSocketResponse {
        event_id: observation.event_id(),
        request_id: observation.request_id().as_str().to_owned(),
        config_revision: observation.config_revision().get(),
        operation: observation.operation().as_str().to_owned(),
        protocol: observation.wire().protocol().to_owned(),
        provider: observation.provider().as_str().to_owned(),
        attempt_index: observation.attempt_index().get(),
        sequence: observation.sequence(),
        payload_included: include_payload,
        requested_model: observation
            .requested_model()
            .map(|model| model.as_str().to_owned()),
        account_id: Some(observation.account_id().as_str().to_owned()),
        event_type: include_payload
            .then(|| observation.wire().event_type())
            .flatten()
            .map(str::to_owned),
    }
}

enum WebSocketPayload<'a> {
    Text(&'a str),
    Bytes(Bytes),
}

impl WebSocketPayload<'_> {
    fn len(&self) -> usize {
        match self {
            Self::Text(text) => text.len(),
            Self::Bytes(bytes) => bytes.len(),
        }
    }

    fn into_bytes(self) -> Bytes {
        match self {
            Self::Text(text) => Bytes::copy_from_slice(text.as_bytes()),
            Self::Bytes(bytes) => bytes,
        }
    }
}

fn websocket_payload(
    wire: &ProtocolWireEvent,
    maximum_bytes: usize,
) -> serde_json::Result<WebSocketPayload<'_>> {
    if let Some(raw) = wire.raw_websocket_message() {
        return Ok(WebSocketPayload::Text(raw));
    }
    if let Some(raw) = wire.raw_json_body() {
        return Ok(WebSocketPayload::Bytes(raw.clone()));
    }
    if wire.has_json_data() {
        let bytes = crate::bounded_json::write(wire.data(), maximum_bytes, Vec::new())?;
        return Ok(WebSocketPayload::Bytes(Bytes::from(bytes)));
    }
    Ok(WebSocketPayload::Bytes(Bytes::new()))
}

fn wire_observation(observation: &RequestObservation) -> RequestCompleted {
    RequestCompleted {
        event_id: observation.event_id().to_owned(),
        request_id: observation.request_id().as_str().to_owned(),
        config_revision: observation.config_revision().get(),
        operation: observation.operation().as_str().to_owned(),
        client_key_id: Some(observation.client_key_id().as_str().to_owned()),
        account_id: observation
            .account_id()
            .map(|account| account.as_str().to_owned()),
        upstream_model: observation
            .upstream_model()
            .map(|model| model.as_str().to_owned()),
        service_tier: observation.service_tier().map(str::to_owned),
        requested_model: observation
            .requested_model()
            .map(|model| model.as_str().to_owned()),
        provider: observation
            .provider()
            .map(|provider| provider.as_str().to_owned()),
        completed_at_ms: millis_since_epoch(observation.completed_at()),
        terminal: RequestTerminal {
            outcome: wire_outcome(observation.outcome()),
            send_state: wire_send_state(observation.send_state()),
            attempt_count: observation.attempt_count(),
            client_status_code: observation.client_status_code(),
            error_code: observation
                .error_kind()
                .map(|error| error.as_str().to_owned()),
        },
        usage: {
            let usage = observation.usage();
            RequestUsage {
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
                cached_tokens: usage.cached_input_tokens,
                cache_write_tokens: usage.cache_write_input_tokens,
                reasoning_tokens: usage.reasoning_output_tokens,
                image_input_tokens: usage.image_input_tokens,
                image_output_tokens: usage.image_output_tokens,
                total_tokens: usage.total_tokens,
                cost: Some(wire_cost(observation)),
                timings: Some(wire_timings(observation)),
                failure: wire_failure(observation),
            }
        },
    }
}

fn wire_outcome(outcome: RequestObservationOutcome) -> RequestOutcome {
    match outcome {
        RequestObservationOutcome::Succeeded => RequestOutcome::Succeeded,
        RequestObservationOutcome::Failed => RequestOutcome::Failed,
        RequestObservationOutcome::Rejected => RequestOutcome::Rejected,
        RequestObservationOutcome::Cancelled => RequestOutcome::Cancelled,
        RequestObservationOutcome::Incomplete => RequestOutcome::Incomplete,
    }
}

fn wire_send_state(send_state: UpstreamSendState) -> SendState {
    match send_state {
        UpstreamSendState::NotSent => SendState::NotSent,
        UpstreamSendState::Sent => SendState::Sent,
        UpstreamSendState::Ambiguous => SendState::Ambiguous,
    }
}

fn wire_cost(observation: &RequestObservation) -> RequestCost {
    let cost = observation.cost();
    RequestCost {
        status: match cost.status() {
            CostEstimateStatus::Known => RequestCostStatus::Known,
            CostEstimateStatus::Unknown => RequestCostStatus::Unknown,
        },
        source: match cost.source() {
            CostSource::ProviderReported => RequestCostSource::ProviderReported,
            CostSource::Calculated => RequestCostSource::Calculated,
            CostSource::Unavailable => RequestCostSource::Unavailable,
        },
        total: cost.total().map(|total| RequestMoney {
            amount: total.amount().canonical(),
            currency: total.currency().as_str().to_owned(),
        }),
    }
}

fn wire_timings(observation: &RequestObservation) -> RequestTimings {
    let timings = observation.timings();
    RequestTimings {
        transport_decision_wait_ms: timings.transport_decision_wait_ms,
        connect_ms: timings.connect_ms,
        headers_ms: timings.headers_ms,
        first_event_ms: timings.first_event_ms,
        first_reasoning_ms: timings.first_reasoning_ms,
        first_text_ms: timings.first_text_ms,
        first_token_ms: timings.first_token_ms,
        provider_processing_ms: timings.provider_processing_ms,
        upstream_response_ms: timings.upstream_response_ms,
        upstream_api_overhead_ms: timings.upstream_api_overhead_ms,
        upstream_engine_ms: timings.upstream_engine_ms,
        latency_ms: timings.latency_ms,
    }
}

fn wire_failure(observation: &RequestObservation) -> Option<RequestFailure> {
    (observation.outcome() != RequestObservationOutcome::Succeeded).then(|| RequestFailure {
        outcome: wire_outcome(observation.outcome()),
        send_state: wire_send_state(observation.send_state()),
        attempt_count: observation.attempt_count(),
        client_status_code: observation.client_status_code(),
        upstream_status_code: observation.upstream_status_code(),
        error_code: observation
            .error_kind()
            .map(|error| error.as_str().to_owned()),
        retry_after_ms: observation.retry_after_ms(),
    })
}

fn millis_since_epoch(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}
