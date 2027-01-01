//! 唯一执行服务的认证、准入、路由与调用编排

use super::failure::{authentication_gateway_error, gateway_error_from_engine, map_routing_error};

use super::admission::{AdmissionLease, settle_unstarted};
use super::contract::{
    AuthenticatedClient, ClientApiKeyUsageSink, ClientAuthenticationError, ClientKeyVerifier,
    ClientTransport, ExecutionRequestMetadata, ExecutionService, PreparedExecutionRequest,
    PreparedRootExecution, StartExecution, StartProviderExecution, StartedExecution, duration_ms,
    new_request_id,
};
use super::drain::ExecutionDrain;
use super::probe_store::{ProbeObservation, TransientExecutionStore};
use super::scope::{
    ActiveRequestAuthority, ActiveRequestLease, ActiveRequestRegistry, AuthorizedExecution,
    BoundExecutionFacts, ExecutionStartGuard, ExecutionTarget, NestedExecutionFacts,
    NestedExecutionGraph, PendingStartExecution, PreparedExecutionStart,
};
use super::{COORDINATION_TIMEOUT, DIAGNOSTIC_TIMEOUT};
use super::{scope::ExecutionAdmission, session::DefaultExecutionSession};
use crate::{
    concurrency::{CapacityWait, ConcurrencyWaitBudget, ConcurrencyWaitQueue},
    diagnostics::TraceContext,
    engine::{
        AttemptCoordinator, EngineError, EntryRejection, ExecutionStore, GatewayEngine,
        ModelRequestId, ModelRouteScope, NewModelRequest, ProbeFailure, ProviderAccountId,
        UpstreamSendState,
        admission::{
            ClientAdmissionDecision, ClientAdmissionPort, ClientAdmissionRejection,
            ClientAdmissionRequest, KeyLimit,
        },
        authentication::{
            ClientAuthenticationRequest, ClientIdentityPort, FrontendAuthenticationDecision,
            FrontendAuthenticationExtensionIndex,
        },
        budget::ClientBudgetPort,
        continuation::{
            ContinuationBinding, NativeContinuationPin, NativeContinuationPort,
            NativeContinuationStoreErrorKind,
        },
        coordinator::CoordinationExtensions,
        extensions::{
            ExecutionExtensionIndex, ExtensionCallScope, FrozenExecutionPlans, FrozenProviders,
        },
        middleware::FrozenMiddlewarePlan,
        nested::{
            AffinityLookupPort, AffinityLookupRequest, AffinityLookupResult,
            BoundModelExecutionRequest, ExecutionEffects, NestedModelExecutionPort,
            NestedModelExecutionRequest,
        },
        observation::{
            FrozenRequestObservationContext, RequestObservationDispatch, RequestObservationScope,
            RequestObserverExtensionIndex,
        },
        policy::{ModelRouteDecision, RequestPolicyContext, RequestPolicyExtensionIndex},
        probe::{
            AccountProbe, AccountProbeError, AccountProbeErrorSource, AccountProbeRequest,
            AccountProbeResult, AccountProbeUpstreamResponse,
        },
        provider::{ProviderRegistry, ProviderRequestObservation},
    },
    error::{GatewayError, GatewayErrorKind},
    event::GatewayEvent,
    identity::ProviderKind,
    lifecycle::{CancellationToken, Deadline, REQUEST_LEASE_TTL},
    operation::Operation,
    policy::{ClientApiKeyId, ClientPolicy},
    provider_ports::{ProviderSessionAffinityPort, ProviderStoreErrorKind},
    routing::{
        DirectAccountModel, FrozenAccountScope, ModelCatalogFilter, ProviderCatalogUnavailable,
        ProviderModelContent, PublicModelDescriptor, PublicModelId, RoutingContext,
        RuntimeSnapshot, UpstreamModelId, request_settings::RequestSettings,
    },
    runtime::{RuntimeSnapshotHandle, RuntimeSnapshotPublisher},
};
use futures::{FutureExt as _, future::BoxFuture, pin_mut, select_biased};
use futures_timer::Delay;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Weak},
    time::{Instant, SystemTime},
};

pub struct DefaultExecutionService {
    snapshots: RuntimeSnapshotHandle,
    /// probe 自身走 transient store，探测失败仍写入持久 store 的 ops_events
    observations: Arc<dyn ExecutionStore>,
    diagnostics: Arc<dyn crate::diagnostics::OperationalDiagnostics>,
    providers: ProviderRegistry,
    admissions: Arc<dyn ClientAdmissionPort>,
    admission_waiting: ConcurrencyWaitQueue<ClientApiKeyId>,
    continuation: Arc<dyn NativeContinuationPort>,
    client_api_key_usage: Arc<dyn ClientApiKeyUsageSink>,
    budget: Option<Arc<dyn ClientBudgetPort>>,
    request_observers: Option<RequestObserverExtensionIndex>,
    request_policies: Option<RequestPolicyExtensionIndex>,
    execution_extensions: Option<ExecutionExtensionIndex>,
    frontend_authentication: Option<FrontendAuthenticationExtensionIndex>,
    session_affinity: Option<Arc<dyn ProviderSessionAffinityPort>>,
    session_protection: Option<Arc<dyn crate::engine::session_protection::SessionProtectionStore>>,
    client_retry: Option<Arc<dyn crate::engine::client_retry::ClientRetryStore>>,
    account_error_protection: Option<Arc<dyn crate::provider_ports::ProviderCooldownPort>>,
    snapshot_refresh: Option<Arc<RuntimeSnapshotPublisher>>,
    require_current_revision: bool,
    active_requests: ActiveRequestRegistry,
    drain: Arc<ExecutionDrain>,
}

impl PendingStartExecution {
    fn into_observation(
        self,
        request_id: &ModelRequestId,
        started_at: SystemTime,
        authorization: &AuthorizedExecution,
        admission_decision_ms: Option<u64>,
        provider_observation: ProviderRequestObservation,
    ) -> (NewModelRequest, Operation) {
        let PendingStartExecution {
            client,
            target,
            operation,
            metadata,
        } = self;
        // 纯协议事实不依赖候选顺序，Provider 仅补充所属会话的旧配置和恢复关联
        let observation = match &operation {
            Operation::Generate(request) => {
                let payload = request.protocol_payload();
                gateway_protocol::request::request_observation(
                    payload.protocol(),
                    payload.body(),
                    payload.context(),
                    provider_observation
                        .previous_reasoning_effort_override
                        .as_deref(),
                )
            }
            _ => Default::default(),
        };
        let (request_kind, subagent_kind) = if let Some(nested) = authorization.nested.as_ref() {
            (
                Some("plugin_child_model".to_owned()),
                Some(nested.initiating_plugin_instance_id.clone()),
            )
        } else if let Some(bound) = authorization.bound.as_ref() {
            (
                Some("plugin_bound_model".to_owned()),
                Some(bound.initiating_plugin_instance_id.clone()),
            )
        } else {
            (observation.request_kind, observation.subagent_kind)
        };
        let new_request = NewModelRequest {
            id: request_id.clone(),
            client_api_key_name_snapshot: client.policy.name_snapshot().map(str::to_owned),
            client_api_key_ref: client.policy.key_id().clone(),
            config_revision: client.snapshot.revision(),
            routing: authorization.account_scope.routing_snapshot(),
            protocol: metadata.protocol,
            operation: operation.kind(),
            endpoint: metadata.endpoint,
            client_transport: metadata.transport.as_str().to_owned(),
            requested_model: target
                .into_public_model(&operation)
                .or(provider_observation.requested_model),
            client_ip: metadata.client_ip,
            user_agent: metadata.user_agent,
            reasoning_effort: observation.reasoning_effort,
            reasoning_preset: observation.reasoning_preset,
            request_kind,
            subagent_kind,
            compact: observation.compact,
            continuation: provider_observation.continuation,
            image_generation_requested: operation.image_generation_requested(),
            admission_decision_ms,
            started_at,
            deadline_at: authorization.deadline_at,
        };
        (new_request, operation)
    }
}

impl DefaultExecutionService {
    #[must_use]
    pub fn new(
        snapshots: RuntimeSnapshotHandle,
        execution: Arc<dyn ExecutionStore>,
        providers: ProviderRegistry,
        admissions: Arc<dyn ClientAdmissionPort>,
        continuation: Arc<dyn NativeContinuationPort>,
        client_api_key_usage: Arc<dyn ClientApiKeyUsageSink>,
        diagnostics: Arc<dyn crate::diagnostics::OperationalDiagnostics>,
    ) -> Self {
        Self {
            snapshots,
            observations: execution,
            diagnostics,
            providers,
            admission_waiting: admissions.admission_wait_queue(),
            admissions,
            continuation,
            client_api_key_usage,
            budget: None,
            request_observers: None,
            request_policies: None,
            execution_extensions: None,
            frontend_authentication: None,
            session_affinity: None,
            session_protection: None,
            client_retry: None,
            account_error_protection: None,
            snapshot_refresh: None,
            require_current_revision: false,
            active_requests: Arc::default(),
            drain: Arc::default(),
        }
    }

    /// 停止准入并退出等待队列，保持在途请求的租约和取消信号
    pub async fn drain_executions(&self) {
        self.drain.close(false).await;
    }

    /// 停止新执行并取消在途请求，等待包括异步收尾在内的会话释放
    pub async fn shutdown_executions(&self) {
        self.drain.close(true).await;
    }

    #[must_use]
    pub fn with_budget(mut self, budget: Arc<dyn ClientBudgetPort>) -> Self {
        self.budget = Some(budget);
        self
    }

    #[must_use]
    pub fn with_account_error_protection(
        mut self,
        store: Arc<dyn crate::provider_ports::ProviderCooldownPort>,
    ) -> Self {
        self.account_error_protection = Some(store);
        self
    }

    #[must_use]
    pub fn with_session_protection(
        mut self,
        store: Arc<dyn crate::engine::session_protection::SessionProtectionStore>,
    ) -> Self {
        self.session_protection = Some(store);
        self
    }

    #[must_use]
    pub fn with_client_retry_store(
        mut self,
        store: Arc<dyn crate::engine::client_retry::ClientRetryStore>,
    ) -> Self {
        self.client_retry = Some(store);
        self
    }

    #[must_use]
    pub fn with_request_observers(mut self, observers: RequestObserverExtensionIndex) -> Self {
        self.request_observers = Some(observers);
        self
    }

    #[must_use]
    pub fn with_request_policies(mut self, policies: RequestPolicyExtensionIndex) -> Self {
        self.request_policies = Some(policies);
        self
    }

    #[must_use]
    pub fn with_execution_extensions(
        mut self,
        execution_extensions: ExecutionExtensionIndex,
    ) -> Self {
        self.execution_extensions = Some(execution_extensions);
        self
    }

    #[must_use]
    pub fn with_frontend_authentication(
        mut self,
        authentication: FrontendAuthenticationExtensionIndex,
    ) -> Self {
        self.frontend_authentication = Some(authentication);
        self
    }

    #[must_use]
    pub fn with_session_affinity(
        mut self,
        session_affinity: Arc<dyn ProviderSessionAffinityPort>,
    ) -> Self {
        self.session_affinity = Some(session_affinity);
        self
    }

    /// 集群准入与独立命令都需要在使用身份前核对权威版本
    #[must_use]
    pub(crate) fn with_snapshot_refresh(
        mut self,
        refresh: Arc<RuntimeSnapshotPublisher>,
        require_current_revision: bool,
    ) -> Self {
        self.snapshot_refresh = Some(refresh);
        self.require_current_revision = require_current_revision;
        self
    }

    fn authenticate_without_usage(
        &self,
        plaintext: &str,
    ) -> Result<AuthenticatedClient, ClientAuthenticationError> {
        let authentication = ClientAuthenticationRequest::bearer(plaintext)
            .map_err(|_| ClientAuthenticationError::InvalidKey)?;
        let snapshot = self
            .snapshots
            .acquire()
            .map_err(|_| ClientAuthenticationError::SnapshotUnavailable)?;
        let policy = snapshot
            .client_policies()
            .filter(|policy| {
                constant_time_equal(plaintext, policy.plaintext_key().expose_for_auth())
            })
            .find(|policy| policy.authorize().is_ok())
            .cloned()
            .ok_or(ClientAuthenticationError::InvalidKey)?;
        let policy = RequestSettings::new(snapshot.clone()).apply_policy(policy);
        Ok(AuthenticatedClient {
            provider_denial: None,
            settings: None,
            snapshot,
            policy,
            authentication: Some(authentication),
        })
    }

    async fn authenticate_request_without_usage(
        &self,
        mut authentication: ClientAuthenticationRequest,
    ) -> Result<AuthenticatedClient, ClientAuthenticationError> {
        let revision = self.confirm_revision().await?;
        let snapshot = match authentication.settings() {
            Some(settings) => settings.snapshot(),
            None => self
                .snapshots
                .acquire()
                .map_err(|_| ClientAuthenticationError::SnapshotUnavailable)?,
        };
        // 已组合中间件的请求不能拼接另一代身份或授权
        if revision.is_some_and(|revision| revision != snapshot.revision()) {
            return Err(ClientAuthenticationError::SnapshotUnavailable);
        }
        let frontend = self
            .frontend_authentication
            .as_ref()
            .and_then(|index| snapshot.extensions().and_then(|set| index.resolve(set)));
        let policy = if let Some(frontend) = frontend {
            match frontend
                .authenticate(&authentication)
                .await
                .map_err(|_| ClientAuthenticationError::ProviderUnavailable)?
            {
                FrontendAuthenticationDecision::Authenticated { principal } => {
                    let id = frontend
                        .client_key_id(&principal)
                        .ok_or(ClientAuthenticationError::InvalidKey)?;
                    snapshot
                        .client_policy(&id)
                        .filter(|policy| policy.authorize().is_ok())
                        .cloned()
                        .ok_or(ClientAuthenticationError::InvalidKey)?
                }
                FrontendAuthenticationDecision::Rejected => {
                    return Err(ClientAuthenticationError::InvalidKey);
                }
                FrontendAuthenticationDecision::NotMatched if frontend.exclusive() => {
                    return Err(ClientAuthenticationError::InvalidKey);
                }
                FrontendAuthenticationDecision::NotMatched => {
                    native_policy(&snapshot, &authentication)?
                }
            }
        } else {
            native_policy(&snapshot, &authentication)?
        };
        let policy = match authentication.settings() {
            Some(settings) => settings.apply_policy(policy),
            None => RequestSettings::new(snapshot.clone()).apply_policy(policy),
        };
        Ok(AuthenticatedClient {
            provider_denial: None,
            settings: authentication.take_settings(),
            snapshot,
            policy,
            authentication: Some(authentication),
        })
    }

    async fn start_inner(&self, request: StartExecution) -> Result<StartedExecution, GatewayError> {
        let StartExecution {
            client,
            public_model,
            operation,
            metadata,
        } = request;
        let prepared = self.prepare_root_execution_inner(client).await?;
        self.start_prepared_with_target(
            prepared,
            ExecutionTarget::Model(public_model),
            operation,
            metadata,
        )
        .await
    }

    async fn start_provider_endpoint_inner(
        &self,
        request: StartProviderExecution,
    ) -> Result<StartedExecution, GatewayError> {
        let StartProviderExecution {
            client,
            provider,
            upstream_model,
            operation,
            metadata,
        } = request;
        let prepared = self.prepare_root_execution_inner(client).await?;
        self.start_prepared_with_target(
            prepared,
            ExecutionTarget::ProviderEndpoint {
                provider,
                upstream_model,
            },
            operation,
            metadata,
        )
        .await
    }

    async fn prepare_root_execution_inner(
        &self,
        mut client: AuthenticatedClient,
    ) -> Result<PreparedRootExecution, GatewayError> {
        // 长连接每次执行都重新鉴权并冻结当前策略，确保限额和授权变更对新请求生效
        let expected_key_id = client.policy.key_id().clone();
        let authentication = client.authentication.clone().ok_or_else(|| {
            GatewayError::new(
                GatewayErrorKind::Internal,
                "Bound execution identity cannot enter the public start path.",
            )
        })?;
        let authentication = match client.settings.clone() {
            Some(settings) => authentication.with_settings(settings),
            None => authentication,
        };
        let provider_denial = client.provider_denial.take();
        client = self
            .authenticate_request_without_usage(authentication)
            .await
            .and_then(|client| {
                (client.policy.key_id() == &expected_key_id)
                    .then_some(client)
                    .ok_or(ClientAuthenticationError::InvalidKey)
            })
            .map_err(authentication_gateway_error)?;
        self.client_api_key_usage
            .record_used(client.policy().key_id());
        client.provider_denial = provider_denial;
        PreparedRootExecution::new(client)
    }

    async fn start_prepared_with_target(
        &self,
        prepared: PreparedRootExecution,
        target: ExecutionTarget,
        operation: Operation,
        metadata: ExecutionRequestMetadata,
    ) -> Result<StartedExecution, GatewayError> {
        let PreparedRootExecution {
            extension_scope,
            client,
            response_control,
            request_id,
            started_at,
            deadline_at,
            cancellation,
            execution_effects,
            execution_effects_baseline,
        } = prepared;
        let authorization = AuthorizedExecution {
            response_control: Some(response_control),
            account_scope: Arc::clone(client.policy.account_scope()),
            deadline_at,
            cancellation,
            extension_scope,
            required_provider: None,
            required_account: None,
            nested: None,
            bound: None,
            graph: client
                .snapshot
                .extensions()
                .map(|_| Arc::new(NestedExecutionGraph::new(execution_effects))),
            execution_effects_baseline,
            nested_permit: None,
        };
        self.start_authorized(
            PendingStartExecution {
                client,
                target,
                operation,
                metadata,
            },
            authorization,
            started_at,
            Some(request_id),
        )
        .await
    }

    fn frozen_providers(&self, snapshot: &Arc<RuntimeSnapshot>) -> FrozenProviders {
        FrozenProviders::for_request(
            &self.providers,
            self.execution_extensions.as_ref(),
            snapshot,
        )
    }

    /// 停用或准备失败的插件账号可能仍在分组里，仅移除缺少执行器的平台
    fn catalog_providers(
        &self,
        client: &AuthenticatedClient,
    ) -> (Arc<FrozenAccountScope>, FrozenProviders) {
        let providers = self.frozen_providers(client.snapshot());
        let mut scope = client.catalog_scope();
        for kind in client.policy.account_scope().provider_kinds() {
            if providers.missing_extension(kind) {
                scope = Arc::new(scope.excluding_provider(kind));
            }
        }
        (scope, providers)
    }

    async fn start_authorized(
        &self,
        mut request: PendingStartExecution,
        mut authorization: AuthorizedExecution,
        started_at: SystemTime,
        request_id: Option<ModelRequestId>,
    ) -> Result<StartedExecution, GatewayError> {
        let request_id = match request_id {
            Some(id) => id,
            None => {
                // 嵌套和绑定执行继承调用链，但各自独立路由、重试和终结
                let id = new_request_id()?;
                authorization.extension_scope = authorization
                    .extension_scope
                    .with_trace(TraceContext::new(id.as_str()));
                id
            }
        };
        // 路由或准入失败也要写入拒绝记录，执行启动后由会话接管登记
        let drain_guard = self
            .drain
            .register(&request_id, &authorization.cancellation)
            .ok_or_else(|| gateway_error_from_engine(&EngineError::Cancelled))?;
        let account_group_ids = authorization
            .account_scope
            .routing_snapshot()
            .groups_snapshot()
            .iter()
            .map(|group| group.id().clone())
            .collect::<Vec<_>>();
        let providers = self.frozen_providers(request.client.snapshot());
        let extensions = providers.extensions.as_ref();
        let upstream_adapters = extensions.and_then(FrozenExecutionPlans::upstream_adapters);
        let middleware = extensions.and_then(FrozenExecutionPlans::middleware);
        let request_policy = self.request_policies.as_ref().and_then(|policies| {
            let generation = request.client.snapshot.extensions()?.clone();
            let plan = policies.resolve(&generation)?;
            Some(
                RequestPolicyContext::new(
                    plan,
                    generation,
                    request_id.clone(),
                    request.client.policy.key_id().clone(),
                    account_group_ids.clone(),
                )
                .with_extension_scope(authorization.extension_scope.clone())
                .with_request_body_limit(
                    request
                        .client
                        .snapshot
                        .responses_max_decompressed_body_bytes(),
                )
                .with_execution_effects(Arc::clone(&authorization.graph.as_ref()?.effects)),
            )
        });
        // 路由插件可以调用 host.model/host.affinity；仅这条扩展路径必须在首次 RPC
        // 前取得父 Key 准入
        // 无策略的原生路由仍保持“先路由、后准入”的既有顺序
        let mut start_guard = None;
        let mut key_rejection = None;
        let request_observation = self.request_observers.as_ref().and_then(|observers| {
            let generation = request.client.snapshot.extensions()?.clone();
            let plan = observers.resolve(&generation)?;
            Some(RequestObservationDispatch::new(
                plan,
                generation,
                FrozenRequestObservationContext::new(
                    request_id.clone(),
                    request.client.snapshot.revision(),
                    RequestObservationScope::new(
                        request.client.policy.key_id().clone(),
                        account_group_ids.clone(),
                    ),
                    request.operation.kind(),
                    request.target.public_model(&request.operation).cloned(),
                    authorization.extension_scope.clone(),
                ),
            ))
        });
        let budget_key_id = request.client.policy.key_id().clone();
        let result = async {
            authorization.account_scope = crate::engine::group_permissions::scope_for_operation(
                &authorization.account_scope,
                &request.operation,
                &[],
                None,
            )?;
            if authorization.cancellation.is_cancelled() {
                return Err(GatewayError::new(
                    GatewayErrorKind::Cancelled,
                    "Parent request was cancelled.",
                ));
            }
            if authorization.deadline_at.is_elapsed() {
                return Err(GatewayError::new(
                    GatewayErrorKind::Timeout,
                    "Request deadline elapsed.",
                ));
            }
            let session_protection = if authorization.nested.is_none() && authorization.bound.is_none()
                && let Some(store) = &self.session_protection
            {
                crate::engine::session_protection::SessionGuard::admit(
                    store, &request.client.snapshot, &budget_key_id, &request.operation,
                ).await?
            } else {
                None
            };
            if request_policy.is_some() {
                start_guard = Some(self.prepare_execution_start(&request, &request_id, &mut authorization, &mut key_rejection).await?);
            }
            let mut routing_context = RoutingContext::default();
            if let Some(provider) = authorization.required_provider.clone() {
                if !authorization.account_scope.provider_kinds().contains(&provider) {
                    return Err(GatewayError::new(
                        GatewayErrorKind::PolicyDenied,
                        "Model provider is outside the frozen account scope.",
                    ));
                }
                routing_context.required_provider = Some(provider);
            }
            let continuation = match request.metadata.previous_response_id.as_ref() {
                Some(previous) => {
                    let resolve = self
                        .continuation
                        .resolve(request.client.policy.key_id(), previous)
                        .fuse();
                    let timeout = Delay::new(COORDINATION_TIMEOUT).fuse();
                    pin_mut!(resolve, timeout);
                    let pin = select_biased! {
                        result = resolve => match result {
                            Ok(pin) => pin,
                            Err(error)
                                if error.kind() == NativeContinuationStoreErrorKind::Unavailable =>
                            {
                                tracing::debug!(request_id = request_id.as_str(), %error, "Continuation affinity 查询失败，退化为外部续接");
                                None
                            }
                            Err(error)
                                if error.kind() == NativeContinuationStoreErrorKind::OwnershipMismatch =>
                            {
                                return Err(GatewayError::new(GatewayErrorKind::PolicyDenied, "Continuation does not belong to this client API key."));
                            }
                            Err(error) => {
                                tracing::warn!(request_id = request_id.as_str(), %error, "Continuation affinity 记录无效，已拒绝续接");
                                return Err(GatewayError::new(GatewayErrorKind::Internal, "Continuation state is invalid."));
                            }
                        },
                        _ = timeout => None,
                    };
                    Some(match pin {
                        Some(pin) if !pin.matches_client(request.client.policy.key_id()) => {
                            return Err(GatewayError::new(GatewayErrorKind::PolicyDenied, "Continuation does not belong to this client API key."));
                        }
                        Some(pin) if !authorization.account_scope.allows(pin.account()) => {
                            return Err(GatewayError::new(GatewayErrorKind::PolicyDenied, "Continuation account is outside the client account scope."));
                        }
                        Some(pin) => ContinuationBinding::Pinned(pin),
                        None => ContinuationBinding::External(previous.clone()),
                    })
                }
                None => None,
            };
            let account_scope = Arc::clone(&authorization.account_scope);
            let plan = match &request.target {
                ExecutionTarget::ProviderEndpoint {
                    provider,
                    upstream_model,
                } => request.client.snapshot.plan_provider_endpoint(
                    provider,
                    upstream_model.as_ref(),
                    &request.operation,
                    account_scope,
                    &routing_context,
                ),
                ExecutionTarget::Model(public_model) => {
                    let mut target_context = routing_context.clone();
                    let target_model = match request_policy.as_ref().filter(|policy| policy.routes_model(public_model)) {
                        Some(policy) => route_model(
                            policy, &request, public_model, &providers, &account_scope, &mut target_context,
                        ).await?,
                        None => public_model.clone(),
                    };
                    let pin = continuation.as_ref().and_then(ContinuationBinding::pinned);
                    let extension_route = ModelRouteScope {
                        client_api_key: request.client.policy.key_id(),
                        account_groups: &account_group_ids,
                        extensions: &authorization.extension_scope,
                        model: public_model.as_str(),
                    };
                    let direct = request.client.snapshot
                        .available_provider_kinds(&account_scope, &target_context)
                        .find_map(|kind| {
                            let provider = providers.get(kind)?;
                            let previous = pin.filter(|pin| pin.provider() == kind)
                                .and_then(NativeContinuationPin::session_state);
                            let model = provider.direct_account_model(
                                &target_model,
                                &request.operation,
                                previous,
                                request.client.snapshot.settings(),
                            )?;
                            middleware.as_ref()
                                .is_none_or(|plan| plan.preserves_model_bindings(extension_route, kind, &model))
                                .then(|| (kind.clone(), provider, model))
                        });
                    if let Some((kind, provider, model)) = direct {
                        let account_scope = match authorization.required_account.as_ref() {
                            Some(id) => Arc::new(account_scope.restricted_to(&Default::default(), &[id.clone()].into())),
                            None => account_scope,
                        };
                        let plan = request.client.snapshot.plan_with_direct_account_model(
                            &target_model,
                            &request.operation,
                            Arc::clone(&account_scope),
                            &target_context,
                            DirectAccountModel {
                                provider: &kind,
                                model: &model,
                                continuation_owner: pin.map(NativeContinuationPin::account),
                            },
                            |account| upstream_adapters.as_ref().is_none_or(|plan| {
                                plan.uses_native_upstream(extension_route, &kind, account)
                            }),
                        )
                        .map_err(map_routing_error)?;
                        // 原生续接已校验固定账号，新请求只在实际选择专用模型时复核父会话
                        if pin.is_none()
                            && let Some(candidate) = plan.candidates().first()
                            && candidate.requires_direct_authentication()
                            && !provider
                                .allows_direct_model_scope(
                                    &request.operation,
                                    request.client.policy.key_id(),
                                    candidate.account_scope(),
                                    plan.account_selection_policy(),
                                )
                                .await
                                .map_err(|error| GatewayError::from_provider(&error))?
                        {
                            request.client.snapshot.plan(
                                &target_model,
                                &request.operation,
                                account_scope,
                                &target_context,
                            )
                        } else {
                            Ok(plan)
                        }
                    } else {
                        request.client.snapshot.plan(
                            &target_model,
                            &request.operation,
                            account_scope,
                            &target_context,
                        )
                    }
                }
            }
            .map_err(map_routing_error)?;
            for candidate in plan.candidates() {
                let kind = candidate.provider();
                if providers.missing_extension(kind) {
                    return Err(unavailable_model_provider());
                }
            }
            if let Some(pin) = continuation.as_ref().and_then(ContinuationBinding::pinned) {
                if !plan.candidates().iter().any(|candidate| candidate.provider() == pin.provider()
                    && candidate.account_scope().allows(pin.account())) {
                    return Err(GatewayError::new(GatewayErrorKind::NoAvailableProvider, "Continuation provider is not available."));
                }
                attach_continuation_session_state(&mut request.operation, pin);
            }
            let guard = match start_guard.take() {
                Some(guard) => guard,
                None => self.prepare_execution_start(&request, &request_id, &mut authorization, &mut key_rejection).await?,
            };
            let execution_effects = authorization
                .graph
                .as_ref()
                .map(|graph| Arc::clone(&graph.effects));
            let extensions =
                CoordinationExtensions::new(continuation, request_observation.clone())
                    .with_provider_denial(request.client.provider_denial.take())
                    .with_session_protection(session_protection)
                    .with_response_control(authorization.response_control.clone())
                    .with_request_policy(request_policy)
                    .with_upstream_adapters(upstream_adapters)
                    .with_execution_effects(
                        execution_effects,
                        authorization.execution_effects_baseline,
                    )
                    .with_middleware(
                        middleware,
                        Arc::from(account_group_ids.clone()),
                        request.metadata.endpoint.clone(),
                        request.metadata.transport,
                    )
                    .with_extension_scope(authorization.extension_scope.clone());
            Ok((plan, extensions, guard))
        }
        .await;
        let result = match result {
            Ok((plan, extensions, guard)) => {
                self.start_session(
                    request,
                    PreparedExecutionStart {
                        request_id: request_id.clone(),
                        started_at,
                        plan,
                        providers,
                        extensions,
                        authorization,
                        guard,
                        drain_guard,
                    },
                )
                .await
            }
            Err(error) => {
                tracing::warn!(
                    request_id = request_id.as_str(),
                    key_id = budget_key_id.as_str(),
                    failure_kind = error.kind().as_str(),
                    "请求在执行前被拒绝"
                );
                let rejection = if let Some((limit, elapsed)) = key_rejection {
                    let completed_at = SystemTime::now();
                    let (snapshot, _) = request.into_observation(
                        &request_id,
                        started_at,
                        &authorization,
                        Some(elapsed),
                        Default::default(),
                    );
                    EntryRejection::KeyLimit {
                        request: Box::new(snapshot),
                        limit,
                        completed_at,
                    }
                } else {
                    EntryRejection::Operational {
                        request_id: request_id.clone(),
                        client_key_id: budget_key_id.clone(),
                        error: error.clone(),
                        latency: started_at.elapsed().unwrap_or_default(),
                    }
                };
                let write = self.observations.record_entry_rejection(rejection).fuse();
                let timeout = Delay::new(COORDINATION_TIMEOUT).fuse();
                pin_mut!(write, timeout);
                select_biased! {
                    result = write => {
                        if let Err(error) = result {
                            tracing::warn!(request_id = request_id.as_str(), operation = "record_entry_rejection", error_kind = ?error.kind(), "入口拒绝观测写入失败");
                        }
                    },
                    _ = timeout => tracing::warn!(request_id = request_id.as_str(), operation = "record_entry_rejection", "入口拒绝观测写入超时"),
                }
                Err(error)
            }
        };
        if let (Some(observation), Err(error)) = (&request_observation, &result) {
            observation.reject(error);
        }
        if result.is_err()
            && let Some(guard) = start_guard.take()
        {
            guard
                .release_failed(
                    self.budget.as_deref(),
                    request_id,
                    &budget_key_id,
                    self.diagnostics.as_ref(),
                )
                .await;
        }
        result
    }

    async fn prepare_execution_start(
        &self,
        request: &PendingStartExecution,
        request_id: &ModelRequestId,
        authorization: &mut AuthorizedExecution,
        key_rejection: &mut Option<(KeyLimit, u64)>,
    ) -> Result<ExecutionStartGuard, GatewayError> {
        let (admission, admission_decision_ms) = if authorization.nested.is_some() {
            let permit = authorization.nested_permit.take().ok_or_else(|| {
                GatewayError::new(
                    GatewayErrorKind::Internal,
                    "Nested execution admission is unavailable.",
                )
            })?;
            (ExecutionAdmission::Nested(permit), None)
        } else {
            let admission_started_at = Instant::now();
            let admission = authorization
                .cancellation
                .run_until_cancelled(self.acquire_client_admission(
                    &request.client,
                    request_id,
                    authorization.deadline_at,
                    authorization.cancellation.clone(),
                ))
                .await
                .ok_or_else(|| {
                    GatewayError::new(
                        GatewayErrorKind::Cancelled,
                        "Request admission was cancelled.",
                    )
                })?
                .inspect_err(|error| {
                    // 只有此处能确定队列属于 Key，内部调用没有客户端 429
                    if matches!(
                        request.metadata.transport,
                        ClientTransport::HttpJson
                            | ClientTransport::HttpSse
                            | ClientTransport::WebSocket
                    ) {
                        *key_rejection = KeyLimit::from_admission_error(error.kind())
                            .map(|limit| (limit, duration_ms(admission_started_at.elapsed())));
                    }
                })?;
            let admission = if let Some(permit) = authorization.nested_permit.take() {
                ExecutionAdmission::Bound(admission, permit)
            } else {
                ExecutionAdmission::Client(admission)
            };
            (admission, Some(duration_ms(admission_started_at.elapsed())))
        };
        let budget = if let Some(budget) = &self.budget {
            match budget
                .register(
                    request.client.policy.key_id().clone(),
                    request_id.clone(),
                    request.client.snapshot.revision(),
                )
                .await
            {
                Ok(registration) => registration,
                Err(error) => {
                    admission.release().await;
                    return Err(error);
                }
            }
        } else {
            Default::default()
        };
        let active_request = authorization.graph.as_ref().map(|graph| {
            self.register_active_request(
                request_id.clone(),
                ActiveRequestAuthority {
                    client: request.client.clone(),
                    account_scope: Arc::clone(&authorization.account_scope),
                    deadline_at: authorization.deadline_at,
                    // 回收嵌套调用权限只取消子作用域，父请求仍需完成响应流终态加工
                    cancellation: authorization.cancellation.child_token(),
                    extension_scope: authorization.extension_scope.clone(),
                    graph: Arc::clone(graph),
                },
            )
        });
        Ok(ExecutionStartGuard {
            admission,
            budget,
            active_request,
            admission_decision_ms,
        })
    }

    async fn start_session(
        &self,
        request: PendingStartExecution,
        prepared: PreparedExecutionStart,
    ) -> Result<StartedExecution, GatewayError> {
        let PreparedExecutionStart {
            request_id,
            started_at,
            plan,
            providers,
            extensions,
            authorization,
            guard: start_guard,
            drain_guard,
        } = prepared;
        let ExecutionStartGuard {
            admission,
            budget,
            active_request,
            admission_decision_ms,
        } = start_guard;
        let observation_provider = match &request.target {
            ExecutionTarget::ProviderEndpoint { provider, .. } => Some(provider),
            ExecutionTarget::Model(_) => plan
                .candidates()
                .iter()
                .find(|candidate| {
                    request
                        .operation
                        .provider_session_state(candidate.provider().as_str())
                        .is_some_and(|state| state.extension_owner().is_none())
                })
                .or_else(|| plan.candidates().first())
                .map(|candidate| candidate.provider()),
        };
        let provider_observation = observation_provider
            .and_then(|candidate| providers.get(candidate))
            .map_or_else(Default::default, |provider| {
                provider.request_observation(&request.operation, request.client.policy.key_id())
            });
        if let Some(nested) = authorization.nested.as_ref() {
            tracing::debug!(
                parent_request_id = nested.parent_request_id.as_str(),
                child_request_id = request_id.as_str(),
                plugin_instance_id = nested.initiating_plugin_instance_id,
                depth = authorization.extension_scope.len(),
                "插件子模型请求已继承父请求身份与 deadline"
            );
        }
        let stream = request.metadata.stream;
        let key_id = request.client.policy.key_id().clone();
        let (new_request, operation) = request.into_observation(
            &request_id,
            started_at,
            &authorization,
            admission_decision_ms,
            provider_observation,
        );
        let mut engine = GatewayEngine::from_frozen(self.observations.clone(), providers);
        engine.budget = budget;
        if let Some(store) = &self.account_error_protection {
            engine = engine.with_account_error_protection(Arc::clone(store));
        }
        // 插件内部调用不共享外部客户端的失败轮次，探测另走 transient engine
        if authorization.nested.is_none()
            && authorization.bound.is_none()
            && let Some(store) = &self.client_retry
        {
            engine = engine.with_client_retry_store(Arc::clone(store));
        }
        let coordinator = AttemptCoordinator::new(engine).with_drain(self.drain.draining.clone());
        let core = match coordinator
            .start_observed(
                new_request,
                operation,
                plan,
                authorization.required_account,
                extensions,
                authorization.cancellation,
            )
            .await
        {
            Ok(core) => core,
            Err(error) => {
                settle_unstarted(
                    self.budget.as_deref(),
                    request_id,
                    &key_id,
                    self.diagnostics.as_ref(),
                )
                .await;
                if let Some(active_request) = active_request {
                    active_request.release();
                }
                admission.release().await;
                return Err(gateway_error_from_engine(&error));
            }
        };
        Ok(StartedExecution {
            request_id,
            created_at: started_at,
            stream,
            session: Box::new(DefaultExecutionSession::new(
                core,
                admission,
                active_request,
                drain_guard,
                Arc::clone(&self.continuation),
                self.budget.clone(),
                self.diagnostics.clone(),
            )),
        })
    }

    fn register_active_request(
        &self,
        request_id: ModelRequestId,
        authority: ActiveRequestAuthority,
    ) -> ActiveRequestLease {
        let authority = Arc::new(authority);
        let mut active = self
            .active_requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let previous = active.insert(request_id.clone(), Arc::downgrade(&authority));
        debug_assert!(previous.is_none(), "model request IDs must be unique");
        drop(active);
        ActiveRequestLease {
            registry: Arc::clone(&self.active_requests),
            request_id,
            authority,
        }
    }

    fn active_request(
        &self,
        request_id: &ModelRequestId,
    ) -> Result<Arc<ActiveRequestAuthority>, GatewayError> {
        let authority = self
            .active_requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(request_id)
            .and_then(Weak::upgrade)
            .ok_or_else(|| {
                GatewayError::new(
                    GatewayErrorKind::PolicyDenied,
                    "Parent model request is not active.",
                )
            })?;
        if authority.cancellation.is_cancelled() {
            return Err(GatewayError::new(
                GatewayErrorKind::Cancelled,
                "Parent request was cancelled.",
            ));
        }
        if authority.deadline_at.is_elapsed() {
            return Err(GatewayError::new(
                GatewayErrorKind::Timeout,
                "Parent request deadline elapsed.",
            ));
        }
        Ok(authority)
    }

    async fn start_nested_inner(
        &self,
        request: NestedModelExecutionRequest,
    ) -> Result<StartedExecution, GatewayError> {
        let NestedModelExecutionRequest {
            parent_request_id,
            initiating_plugin_instance_id,
            public_model,
            operation,
            mut metadata,
            provider,
            account,
            parent_account,
        } = request;
        let parent = self.active_request(&parent_request_id)?;
        if parent.extension_scope.len() >= ExtensionCallScope::MAXIMUM_DEPTH {
            return Err(GatewayError::new(
                GatewayErrorKind::PolicyDenied,
                "Nested model execution depth is exhausted.",
            ));
        }
        let extension_scope = parent
            .extension_scope
            .extending(initiating_plugin_instance_id.clone())
            .ok_or_else(|| {
                GatewayError::new(
                    GatewayErrorKind::PolicyDenied,
                    "Recursive plugin model execution is not allowed.",
                )
            })?;
        let (account_scope, required_provider) = restrict_model_execution_scope(
            parent.account_scope.as_ref(),
            provider,
            account.as_ref(),
            parent_account.as_ref(),
        )?;
        let nested_permit = parent.graph.acquire()?;
        // Core.start 之后的路由/Provider 可以继续调用外部系统；在进入子执行前即按
        // 可能已出站记水位，不能让父 attempt 随后的 `not_sent` 触发重放
        parent.graph.effects.observe();
        let execution_effects_baseline = parent.graph.effects.epoch();
        metadata.endpoint = "host.model".to_owned();
        metadata.transport = ClientTransport::InternalPlugin;
        metadata.inherit_request_origin(&extension_scope);
        let authorization = AuthorizedExecution {
            account_scope,
            response_control: None,
            deadline_at: parent.deadline_at,
            cancellation: parent.cancellation.child_token(),
            extension_scope,
            required_provider,
            required_account: account,
            nested: Some(NestedExecutionFacts {
                parent_request_id,
                initiating_plugin_instance_id,
            }),
            bound: None,
            graph: Some(Arc::clone(&parent.graph)),
            execution_effects_baseline,
            nested_permit: Some(nested_permit),
        };
        self.start_authorized(
            PendingStartExecution {
                client: parent.client.clone(),
                target: ExecutionTarget::Model(public_model),
                operation,
                metadata,
            },
            authorization,
            SystemTime::now(),
            None,
        )
        .await
    }

    async fn client_for_key_id(
        &self,
        client_key_id: &ClientApiKeyId,
        settings: Option<RequestSettings>,
    ) -> Result<AuthenticatedClient, GatewayError> {
        if settings.is_none()
            && let Some(refresh) = &self.snapshot_refresh
        {
            // 独立命令没有目录刷新任务，绑定身份时仍主动重建快照
            let revision = if self.require_current_revision {
                refresh.confirm_revision().await
            } else {
                refresh.refresh().await
            };
            revision.map_err(|_| GatewayError::runtime_configuration_unavailable())?;
        }
        let snapshot = settings
            .as_ref()
            .map(|settings| settings.snapshot())
            .map_or_else(|| self.snapshots.acquire(), Ok)
            .map_err(|_| GatewayError::runtime_configuration_unavailable())?;
        let policy = snapshot
            .client_policy(client_key_id)
            .cloned()
            .ok_or_else(|| {
                GatewayError::new(
                    GatewayErrorKind::Unauthorized,
                    "Client API key no longer exists.",
                )
            })?;
        policy.authorize().map_err(|_| {
            GatewayError::new(
                GatewayErrorKind::PolicyDenied,
                "Client API key is disabled.",
            )
        })?;
        Ok(AuthenticatedClient {
            provider_denial: None,
            policy: match &settings {
                Some(settings) => settings.apply_policy(policy),
                None => RequestSettings::new(snapshot.clone()).apply_policy(policy),
            },
            settings,
            snapshot,
            authentication: None,
        })
    }

    async fn start_bound_model_inner(
        &self,
        request: BoundModelExecutionRequest,
    ) -> Result<StartedExecution, GatewayError> {
        let BoundModelExecutionRequest {
            client,
            initiating_plugin_instance_id,
            cancellation,
            extension_scope,
            public_model,
            operation,
            mut metadata,
            provider,
            account,
        } = request;
        if cancellation.is_cancelled() {
            return Err(GatewayError::new(
                GatewayErrorKind::Cancelled,
                "Bound plugin invocation was cancelled.",
            ));
        }
        if extension_scope.len() >= ExtensionCallScope::MAXIMUM_DEPTH {
            return Err(GatewayError::new(
                GatewayErrorKind::PolicyDenied,
                "Plugin model execution depth exceeded.",
            ));
        }
        let extension_scope = extension_scope
            .extending(initiating_plugin_instance_id.clone())
            .ok_or_else(|| {
                GatewayError::new(
                    GatewayErrorKind::PolicyDenied,
                    "Plugin model execution scope is recursive.",
                )
            })?;
        let now = SystemTime::now();
        let deadline_at =
            Deadline::from_timeout(now, client.execution_timeout()).ok_or_else(|| {
                GatewayError::new(GatewayErrorKind::Internal, "System clock is invalid.")
            })?;
        let (account_scope, required_provider) = restrict_model_execution_scope(
            client.policy.account_scope().as_ref(),
            provider,
            account.as_ref(),
            None,
        )?;
        // 连接承载多个独立执行；递归预算和副作用只在本次执行的子调用图内共享
        // 父调用的取消继续向子执行传播，不能因新建执行丢失扩展调用链
        let graph = Arc::new(NestedExecutionGraph::new(Arc::new(
            ExecutionEffects::default(),
        )));
        let permit = graph.acquire()?;
        let execution_effects_baseline = graph.effects.epoch();
        metadata.endpoint = "host.model".to_owned();
        metadata.transport = ClientTransport::InternalPlugin;
        metadata.inherit_request_origin(&extension_scope);
        self.client_api_key_usage
            .record_used(client.policy.key_id());
        self.start_authorized(
            PendingStartExecution {
                client,
                target: ExecutionTarget::Model(public_model),
                operation,
                metadata,
            },
            AuthorizedExecution {
                account_scope,
                response_control: None,
                deadline_at,
                cancellation: cancellation.child_token(),
                extension_scope,
                required_provider,
                required_account: account,
                nested: None,
                bound: Some(BoundExecutionFacts {
                    initiating_plugin_instance_id,
                }),
                graph: Some(graph),
                execution_effects_baseline,
                nested_permit: Some(permit),
            },
            now,
            None,
        )
        .await
    }

    async fn lookup_affinity_inner(
        &self,
        request: AffinityLookupRequest,
    ) -> Result<Option<AffinityLookupResult>, GatewayError> {
        let AffinityLookupRequest {
            parent_request_id,
            provider,
            key,
        } = request;
        let parent = self.active_request(&parent_request_id)?;
        if !parent.account_scope.provider_kinds().contains(&provider) {
            return Err(GatewayError::new(
                GatewayErrorKind::PolicyDenied,
                "Affinity provider is outside the frozen authorization scope.",
            ));
        }
        let affinity = self.session_affinity.as_ref().ok_or_else(|| {
            GatewayError::new(
                GatewayErrorKind::PolicyDenied,
                "Provider session affinity is unavailable.",
            )
        })?;
        let account = {
            let load = affinity.load(&provider, &key).fuse();
            let timeout = Delay::new(COORDINATION_TIMEOUT).fuse();
            pin_mut!(load, timeout);
            select_biased! {
                result = load => result.map_err(|error| match error.kind() {
                    ProviderStoreErrorKind::Unavailable => GatewayError::new(
                        GatewayErrorKind::ProviderInfrastructureUnavailable,
                        "Provider session affinity is temporarily unavailable.",
                    ),
                    ProviderStoreErrorKind::InvalidData | ProviderStoreErrorKind::Conflict => {
                        GatewayError::new(GatewayErrorKind::Internal, "Provider session affinity is invalid.")
                    }
                })?,
                _ = timeout => return Err(GatewayError::new(
                    GatewayErrorKind::ProviderInfrastructureUnavailable,
                    "Provider session affinity lookup timed out.",
                )),
            }
        };
        let Some(binding) = account else {
            return Ok(None);
        };
        let account = binding.account_id().clone();
        if !parent.account_scope.allows(&account)
            || parent.account_scope.account_provider(&account) != Some(&provider)
        {
            return Ok(None);
        }
        Ok(Some(AffinityLookupResult::new(provider, account)))
    }

    async fn confirm_revision(
        &self,
    ) -> Result<Option<crate::routing::ConfigRevision>, ClientAuthenticationError> {
        match &self.snapshot_refresh {
            Some(publisher) => publisher
                .confirm_revision()
                .await
                .map(Some)
                .map_err(|_| ClientAuthenticationError::SnapshotUnavailable),
            None => Ok(None),
        }
    }

    async fn verify_admission_revision(
        &self,
        client: &AuthenticatedClient,
        observed: Option<crate::routing::ConfigRevision>,
    ) -> Result<(), GatewayError> {
        let Some(publisher) = &self.snapshot_refresh else {
            return Ok(());
        };
        let current = match observed {
            Some(revision) => publisher.confirm_observed_revision(revision).await,
            None => publisher.confirm_revision().await,
        };
        if current.ok() != Some(client.snapshot.revision()) {
            return Err(authentication_gateway_error(
                ClientAuthenticationError::SnapshotUnavailable,
            ));
        }
        Ok(())
    }

    async fn acquire_client_admission(
        &self,
        client: &AuthenticatedClient,
        request_id: &ModelRequestId,
        deadline_at: Deadline,
        cancellation: CancellationToken,
    ) -> Result<AdmissionLease, GatewayError> {
        let policy = client.snapshot.client_queue_policy();
        let limits = client.policy.limits();
        let key = client.policy.key_id();
        if self.require_current_revision {
            // 只复用这次预算检查同时取得的版本，授权失效仍优先于预算拒绝
            let checked = match &self.budget {
                Some(budget) => budget.admit(key.clone(), client.snapshot.revision()).await,
                None => Ok(None),
            };
            match checked {
                Ok(revision) => self.verify_admission_revision(client, revision).await?,
                Err(error) => {
                    // 预算存储不可用时已拒绝发送，避免再向拥塞的存储发起一次复核
                    if error.kind() != GatewayErrorKind::ProviderInfrastructureUnavailable {
                        self.verify_admission_revision(client, None).await?;
                    }
                    return Err(error);
                }
            }
        }
        let budget = ConcurrencyWaitBudget::new(
            Some(self.drain.draining.clone()),
            client.snapshot.revision().get(),
        );
        let mut waiting =
            CapacityWait::new(&self.admission_waiting, policy, deadline_at.at(), &budget);
        let mut admission = AdmissionLease {
            port: Arc::clone(&self.admissions),
            diagnostics: self.diagnostics.clone(),
            client_api_key_id: key.clone(),
            model_request_id: request_id.clone(),
            armed: false,
            renewal: None,
        };
        loop {
            let remaining = deadline_at.bounded(REQUEST_LEASE_TTL);
            if remaining.is_zero() {
                return Err(GatewayError::new(
                    GatewayErrorKind::Timeout,
                    "Request deadline elapsed.",
                ));
            }
            // 在发送原子准入之前接管取消清理，覆盖 Redis 已取得租约但返回尚未被观察的窗口
            admission.armed = true;
            let acquire_started = Instant::now();
            let acquire = self
                .admissions
                .admit(ClientAdmissionRequest {
                    model_request_id: request_id.clone(),
                    client_api_key_id: key.clone(),
                    lease_ttl: remaining,
                    allow_concurrency_acquire: limits.max_concurrency == 0 || waiting.can_try(key),
                    queue_claim: waiting.claim(key),
                    limits,
                })
                .fuse();
            let timeout = deadline_at.wait().fuse();
            pin_mut!(acquire, timeout);
            let decision = select_biased! {
                result = acquire => result.map_err(|source| GatewayError::new(GatewayErrorKind::NoAvailableProvider, "Request admission is temporarily unavailable.").with_source(source))?,
                _ = timeout => return Err(GatewayError::new(GatewayErrorKind::Timeout, "Request deadline elapsed.")),
            };
            match decision {
                ClientAdmissionDecision::Granted => {
                    waiting.acquired(key);
                    admission.renewal = Some(self.admissions.maintain(
                        key,
                        request_id,
                        deadline_at,
                        Some(remaining.saturating_sub(acquire_started.elapsed())),
                        cancellation.clone(),
                    ));
                    if !waiting.elapsed().is_zero() {
                        tracing::info!(
                            request_id = request_id.as_str(),
                            queue_layer = "client_key",
                            queue_wait_ms = duration_ms(waiting.elapsed()),
                            "排队请求已取得 Key 并发槽位"
                        );
                    }
                    return Ok(admission);
                }
                ClientAdmissionDecision::Rejected(reason) => {
                    admission.armed = false;
                    match reason {
                        ClientAdmissionRejection::RateLimited => {
                            return Err(GatewayError::new(
                                GatewayErrorKind::KeyRateLimited,
                                KeyLimit::Rate.message(),
                            ));
                        }
                        ClientAdmissionRejection::ConcurrencyLimited if policy.max_waiting == 0 => {
                            return Err(GatewayError::new(
                                GatewayErrorKind::KeyConcurrencyLimited,
                                KeyLimit::Concurrency.message(),
                            ));
                        }
                        ClientAdmissionRejection::ConcurrencyLimited => {}
                    }
                    if !self.require_current_revision
                        && waiting.elapsed().is_zero()
                        && let Some(budget) = &self.budget
                    {
                        budget
                            .admit(key.clone(), client.snapshot.revision())
                            .await?;
                    }
                    waiting.wait(std::slice::from_ref(key)).await.map_err(|error| {
                        tracing::info!(request_id = request_id.as_str(), queue_layer = "client_key", queue_wait_ms = duration_ms(waiting.elapsed()), reason = %error, "Key 排队请求被拒绝");
                        error.gateway_error()
                    })?;
                    self.verify_admission_revision(client, None).await?;
                }
            }
        }
    }

    async fn probe_inner(
        &self,
        request: AccountProbeRequest,
        frozen: Option<Arc<crate::routing::RuntimeSnapshot>>,
    ) -> Result<AccountProbeResult, AccountProbeError> {
        let AccountProbeRequest {
            target,
            provider_kind,
            upstream_model,
            operation,
        } = request;
        let observed = ProbeObservation {
            provider_kind: provider_kind.clone(),
            account_id: target.account_id().clone(),
            upstream_model: upstream_model.clone(),
        };
        let snapshot = frozen
            .map_or_else(|| self.snapshots.acquire(), Ok)
            .map_err(|_| GatewayError::runtime_configuration_unavailable())?;
        let public_model =
            PublicModelId::new(upstream_model.as_str().to_owned()).map_err(|_| {
                GatewayError::new(GatewayErrorKind::Unsupported, "Requested model is invalid.")
            })?;
        let routing_context = RoutingContext {
            required_provider: Some(provider_kind),
            ..RoutingContext::default()
        };
        let plan = snapshot
            .plan_diagnostic(&public_model, &operation, &routing_context)
            .map_err(map_routing_error)?;
        let started_at = SystemTime::now();
        let deadline_at = started_at.checked_add(DIAGNOSTIC_TIMEOUT).ok_or_else(|| {
            GatewayError::new(GatewayErrorKind::Internal, "System clock is invalid.")
        })?;
        let request_id = new_request_id()?;
        let actor = ClientApiKeyId::new("admin_connection_test")
            .map_err(|_| GatewayError::new(GatewayErrorKind::Internal, "Invalid admin actor."))?;
        let new_request = NewModelRequest {
            id: request_id,
            client_api_key_name_snapshot: None,
            client_api_key_ref: actor,
            config_revision: plan.config_revision(),
            routing: crate::routing::AccountRoutingSnapshot::all(),
            protocol: "admin_connection_test".to_owned(),
            operation: operation.kind(),
            endpoint: "/api/admin/accounts/connection-test".to_owned(),
            client_transport: ClientTransport::InternalProbe.as_str().to_owned(),
            requested_model: Some(public_model),
            client_ip: None,
            user_agent: None,
            reasoning_effort: None,
            reasoning_preset: None,
            request_kind: Some("account_connection_test".to_owned()),
            subagent_kind: None,
            compact: false,
            continuation: Default::default(),
            image_generation_requested: false,
            admission_decision_ms: None,
            started_at,
            deadline_at: deadline_at.into(),
        };
        let providers = self.frozen_providers(&snapshot);
        let transient: Arc<dyn ExecutionStore> = Arc::new(TransientExecutionStore);
        let coordinator = AttemptCoordinator::new(GatewayEngine::from_frozen(transient, providers));
        let mut session = match coordinator
            .start_diagnostic(
                new_request,
                operation,
                plan,
                target,
                None,
                CancellationToken::new(),
            )
            .await
        {
            Ok(session) => session,
            Err(error) => {
                return Err(self
                    .observe_probe_failure(&observed, started_at, &error)
                    .await);
            }
        };
        let events = session.collect_uncommitted().await;
        let events = match events {
            Ok(events) => events,
            Err(error) => {
                return Err(self
                    .observe_probe_failure(&observed, started_at, &error)
                    .await);
            }
        };
        if let Err(error) = session.commit_downstream(Some(200)).await {
            return Err(self
                .observe_probe_failure(&observed, started_at, &error)
                .await);
        }
        Ok(AccountProbeResult {
            text: events
                .into_iter()
                .flat_map(|event| event.into_parts().0)
                .filter_map(|fact| match fact {
                    GatewayEvent::TextDelta(delta) => Some(delta.text),
                    _ => None,
                })
                .collect(),
        })
    }

    /// 探测失败先记录脱敏分类事实，再把请求局部的原始上游响应交给认证管理端
    async fn observe_probe_failure(
        &self,
        observed: &ProbeObservation,
        started_at: SystemTime,
        error: &EngineError,
    ) -> AccountProbeError {
        let (source, send_state, upstream_response) = match error {
            EngineError::Provider(provider_error) => {
                let upstream_response = AccountProbeUpstreamResponse::from_provider(provider_error);
                let has_upstream_facts = provider_error.send_state() != UpstreamSendState::NotSent
                    || provider_error.upstream_code().is_some()
                    || provider_error.client_visible_upstream_error().is_some()
                    || upstream_response.is_some();
                let source = if has_upstream_facts {
                    AccountProbeErrorSource::Upstream
                } else {
                    AccountProbeErrorSource::Provider
                };
                (source, Some(provider_error.send_state()), upstream_response)
            }
            _ => (AccountProbeErrorSource::Gateway, None, None),
        };
        let mut failure = AccountProbeError::new(
            gateway_error_from_engine(error),
            source,
            send_state,
            upstream_response,
        );
        if let EngineError::Provider(provider_error) = error {
            if source == AccountProbeErrorSource::Provider {
                failure.proxy_hint = provider_error
                    .diagnostic()
                    .and_then(|diagnostic| diagnostic.proxy_hint());
            }
            let latency = started_at.elapsed().unwrap_or_default();
            let latency_ms = u64::try_from(latency.as_millis()).unwrap_or(u64::MAX);
            tracing::warn!(
                target: "gateway_probe",
                provider_kind = observed.provider_kind.as_str(),
                account_id = observed.account_id.as_str(),
                upstream_model = observed.upstream_model.as_str(),
                failure_kind = provider_error.kind().as_str(),
                send_state = ?provider_error.send_state(),
                upstream_status = ?provider_error.upstream_status(),
                diagnostic_stage = ?provider_error.diagnostic().and_then(|diagnostic| diagnostic.stage()),
                diagnostic_code = ?provider_error.diagnostic().and_then(|diagnostic| diagnostic.code()),
                latency_ms,
                "账号连接测试失败"
            );
            if let Err(store_error) = self
                .observations
                .record_probe_failure(ProbeFailure {
                    provider_kind: observed.provider_kind.clone(),
                    account_id: observed.account_id.clone(),
                    upstream_model_id: observed.upstream_model.clone(),
                    error: provider_error.stable_snapshot(),
                    latency,
                })
                .await
            {
                tracing::warn!(
                    operation = "record_probe_failure",
                    provider_kind = observed.provider_kind.as_str(),
                    account_id = observed.account_id.as_str(),
                    error_kind = ?store_error.kind(),
                    "账号连接测试观测写入失败，测试结果不受影响"
                );
            }
        }
        failure
    }
}

impl ExecutionService for DefaultExecutionService {
    fn has_endpoint(&self, method: &str, path: &str, websocket: bool) -> bool {
        self.snapshots.acquire().is_ok_and(|snapshot| {
            snapshot
                .registry()
                .endpoints()
                .is_some_and(|endpoints| endpoints.contains(method, path, websocket))
        })
    }

    fn confirm_configuration(&self) -> BoxFuture<'_, Result<(), GatewayError>> {
        Box::pin(async move {
            self.confirm_revision()
                .await
                .map(|_| ())
                .map_err(authentication_gateway_error)
        })
    }

    fn request_settings(&self) -> Option<RequestSettings> {
        self.snapshots.acquire().ok().map(RequestSettings::new)
    }

    fn authenticate(
        &self,
        plaintext: &str,
    ) -> Result<AuthenticatedClient, ClientAuthenticationError> {
        let client = self.authenticate_without_usage(plaintext)?;
        self.client_api_key_usage
            .record_used(client.policy().key_id());
        Ok(client)
    }

    fn authenticate_request(
        &self,
        request: ClientAuthenticationRequest,
    ) -> BoxFuture<'_, Result<AuthenticatedClient, ClientAuthenticationError>> {
        Box::pin(async move {
            let client = self.authenticate_request_without_usage(request).await?;
            self.client_api_key_usage
                .record_used(client.policy().key_id());
            Ok(client)
        })
    }

    fn verify_request(
        &self,
        request: ClientAuthenticationRequest,
    ) -> BoxFuture<'_, Result<AuthenticatedClient, ClientAuthenticationError>> {
        Box::pin(self.authenticate_request_without_usage(request))
    }

    fn public_models(&self, client: &AuthenticatedClient) -> Vec<PublicModelId> {
        let (scope, _) = self.catalog_providers(client);
        let snapshot = client.snapshot();
        let mut models = snapshot.public_models_for_scope(&scope);
        if let Some(denial) = client.provider_denial() {
            // 静态别名会出现在每个平台的目录中，只移除仅指向受限平台的条目
            models.retain(|model| {
                !snapshot.contains_public_model_for_provider(model, &denial.provider)
                    || snapshot.contains_public_model_for_scope(model, &scope)
            });
        }
        models
    }

    fn client_model_catalog<'a>(
        &'a self,
        client: &'a AuthenticatedClient,
        filter: ModelCatalogFilter<'a>,
        client_version: &'a str,
        peer_route: Option<&'a http::HeaderValue>,
    ) -> BoxFuture<'a, Result<Vec<PublicModelDescriptor>, ProviderCatalogUnavailable>> {
        Box::pin(async move {
            let protocol = filter.protocol();
            let (scope, providers) = self.catalog_providers(client);
            let scope = &scope;
            let adapters = providers
                .extensions
                .as_ref()
                .and_then(FrozenExecutionPlans::upstream_adapters);
            let groups = scope
                .routing_snapshot()
                .groups_snapshot()
                .iter()
                .map(|group| group.id().clone())
                .collect::<Vec<_>>();
            let extensions = ExtensionCallScope::default();
            let mut result = Vec::new();
            let mut seen = BTreeSet::new();
            for kind in scope.provider_kinds() {
                let provider = providers.get(kind).ok_or(ProviderCatalogUnavailable)?;
                let Some(models) = provider
                    .query_client_model_catalog(
                        client.policy.key_id(),
                        scope,
                        protocol,
                        client_version,
                        peer_route,
                        adapters.is_some(),
                    )
                    .await?
                else {
                    for profile in
                        client
                            .snapshot
                            .profiles_for_provider_scope(kind, scope, Some(filter))
                    {
                        if seen.insert(profile.model().clone()) {
                            result.push(PublicModelDescriptor::Adapted(profile));
                        }
                    }
                    continue;
                };
                let contributions: Vec<_> = client
                    .snapshot
                    .contributed_models_for_scope(kind, scope, Some(protocol))
                    .collect();
                let mut contributed_by_model = BTreeMap::new();
                if !contributions.is_empty()
                    && models
                        .iter()
                        .any(|entry| matches!(entry.content, ProviderModelContent::Adapted(_)))
                {
                    contributed_by_model.extend(
                        contributions
                            .iter()
                            .map(|model| (&model.id, &model.presentation)),
                    );
                }
                // 适配器按公开名称绑定，即使目标相同，别名与原名也可能有不同的原生账号
                let project =
                    |model: PublicModelId, source: &crate::routing::ProviderModelDescriptor| {
                        let route = ModelRouteScope {
                            client_api_key: client.policy.key_id(),
                            account_groups: &groups,
                            extensions: &extensions,
                            model: model.as_str(),
                        };
                        source.for_public_model(
                            model.clone(),
                            &contributed_by_model,
                            |feature, accounts| {
                                client.snapshot.supports_native_feature(
                                    kind,
                                    &source.model,
                                    feature,
                                ) && adapters.as_ref().is_none_or(|plan| {
                                    accounts.iter().any(|account| {
                                        plan.uses_native_upstream(route, kind, account)
                                    })
                                })
                            },
                        )
                    };
                // 保留上游顺序和目标模型的原生正文
                let by_id = models
                    .iter()
                    .map(|entry| (entry.model.as_str(), entry))
                    .collect::<BTreeMap<_, _>>();
                for entry in &models {
                    let target = client.snapshot.mapped_model(entry.model.as_str());
                    if !scope.allows_provider_model(kind, &target) {
                        continue;
                    }
                    let Some(source) = by_id.get(target.as_str()) else {
                        continue;
                    };
                    let model = PublicModelId::new(entry.model.as_str().to_owned())
                        .map_err(|_| ProviderCatalogUnavailable)?;
                    // 原生目录可能比路由快照更新，不能向客户端公布当前已知不可路由的模型
                    if !client
                        .snapshot
                        .contains_public_model_for_provider(&model, kind)
                    {
                        continue;
                    }
                    if seen.insert(model.clone()) {
                        result.push(project(model, source));
                    }
                }
                for model in client.snapshot.public_models_for_provider(kind) {
                    let target = client.snapshot.mapped_model(model.as_str());
                    if !scope.allows_provider_model(kind, &target) {
                        continue;
                    }
                    if target == model.as_str() || seen.contains(&model) {
                        continue;
                    }
                    if !client
                        .snapshot
                        .contains_public_model_for_provider(&model, kind)
                    {
                        continue;
                    }
                    if let Some(source) = by_id.get(target.as_str()) {
                        seen.insert(model.clone());
                        result.push(project(model, source));
                    }
                }
                // 没有 Provider 目录条目的适配模型仍由当前授权账号贡献
                for model in contributions {
                    if seen.insert(model.id.clone()) {
                        result.push(PublicModelDescriptor::Adapted(model.public_profile()));
                    }
                }
            }
            Ok(result)
        })
    }

    fn contains_public_model(&self, client: &AuthenticatedClient, model: &PublicModelId) -> bool {
        let (scope, _) = self.catalog_providers(client);
        client
            .snapshot
            .contains_public_model_for_scope(model, &scope)
    }

    fn prepare_execution(
        &self,
        client: AuthenticatedClient,
    ) -> BoxFuture<'_, Result<PreparedRootExecution, GatewayError>> {
        Box::pin(async move { self.prepare_root_execution_inner(client).await })
    }

    fn middleware_plan(&self, prepared: &PreparedRootExecution) -> Option<FrozenMiddlewarePlan> {
        let generation = prepared.client.snapshot.extensions()?.clone();
        self.execution_extensions.as_ref()?.middleware(&generation)
    }

    fn prepare_plugin_execution(
        &self,
        client_key_id: &ClientApiKeyId,
    ) -> BoxFuture<'_, Result<PreparedRootExecution, GatewayError>> {
        let client_key_id = client_key_id.clone();
        Box::pin(async move {
            let client = self.client_for_key_id(&client_key_id, None).await?;
            self.client_api_key_usage
                .record_used(client.policy.key_id());
            PreparedRootExecution::new(client)
        })
    }

    fn start_prepared(
        &self,
        prepared: PreparedRootExecution,
        request: PreparedExecutionRequest,
    ) -> BoxFuture<'_, Result<StartedExecution, GatewayError>> {
        Box::pin(async move {
            self.start_prepared_with_target(
                prepared,
                ExecutionTarget::Model(request.public_model),
                request.operation,
                request.metadata,
            )
            .await
        })
    }

    fn start_prepared_provider_endpoint(
        &self,
        prepared: PreparedRootExecution,
        provider: ProviderKind,
        upstream_model: Option<UpstreamModelId>,
        operation: Operation,
        metadata: ExecutionRequestMetadata,
    ) -> BoxFuture<'_, Result<StartedExecution, GatewayError>> {
        Box::pin(async move {
            self.start_prepared_with_target(
                prepared,
                ExecutionTarget::ProviderEndpoint {
                    provider,
                    upstream_model,
                },
                operation,
                metadata,
            )
            .await
        })
    }

    fn start(
        &self,
        request: StartExecution,
    ) -> BoxFuture<'_, Result<StartedExecution, GatewayError>> {
        Box::pin(async move { self.start_inner(request).await })
    }

    fn start_provider_endpoint(
        &self,
        request: StartProviderExecution,
    ) -> BoxFuture<'_, Result<StartedExecution, GatewayError>> {
        Box::pin(async move { self.start_provider_endpoint_inner(request).await })
    }

    fn live_gateway(&self) -> Option<Arc<dyn crate::live::LiveGateway>> {
        let snapshot = self.snapshots.acquire().ok()?;
        let providers = self.frozen_providers(&snapshot);
        snapshot
            .registry()
            .iter()
            .find_map(|entry| providers.get(entry.id)?.live_gateway())
    }
}

impl ClientIdentityPort for DefaultExecutionService {
    fn resolve_client(
        &self,
        client_key_id: ClientApiKeyId,
        settings: Option<RequestSettings>,
    ) -> BoxFuture<'_, Result<AuthenticatedClient, GatewayError>> {
        Box::pin(async move { self.client_for_key_id(&client_key_id, settings).await })
    }

    fn verify_client(
        &self,
        request: ClientAuthenticationRequest,
    ) -> BoxFuture<'_, Result<AuthenticatedClient, GatewayError>> {
        Box::pin(async move {
            let cancellation = request
                .invocation()
                .map(|origin| origin.cancellation.clone());
            let verification = self.verify_request(request).fuse();
            pin_mut!(verification);
            match cancellation {
                Some(cancellation) => {
                    let cancelled = cancellation.cancelled().fuse();
                    pin_mut!(cancelled);
                    select_biased! {
                        () = cancelled => Err(GatewayError::new(GatewayErrorKind::Cancelled, "Client verification was cancelled.")),
                        result = verification => result.map_err(authentication_gateway_error),
                    }
                }
                None => verification.await.map_err(authentication_gateway_error),
            }
        })
    }
}

impl NestedModelExecutionPort for DefaultExecutionService {
    fn models(
        &self,
        client: AuthenticatedClient,
        cancellation: CancellationToken,
        protocol: String,
        client_version: String,
    ) -> BoxFuture<'_, Result<Vec<PublicModelId>, GatewayError>> {
        Box::pin(async move {
            let cancelled = cancellation.cancelled().fuse();
            let timeout = Delay::new(DIAGNOSTIC_TIMEOUT).fuse();
            let catalog = self
                .client_model_catalog(
                    &client,
                    ModelCatalogFilter::Protocol(&protocol),
                    &client_version,
                    None,
                )
                .fuse();
            pin_mut!(cancelled, timeout, catalog);
            let models = select_biased! {
                () = cancelled => return Err(GatewayError::new(GatewayErrorKind::Cancelled, "Model catalog call was cancelled.")),
                () = timeout => return Err(GatewayError::new(GatewayErrorKind::Timeout, "Model catalog deadline elapsed.")),
                result = catalog => result.map_err(|_| GatewayError::new(GatewayErrorKind::Internal, "Model catalog is unavailable."))?,
            };
            Ok(models
                .into_iter()
                .map(PublicModelDescriptor::into_model)
                .collect())
        })
    }

    fn start(
        &self,
        request: NestedModelExecutionRequest,
    ) -> BoxFuture<'_, Result<StartedExecution, GatewayError>> {
        Box::pin(async move { self.start_nested_inner(request).await })
    }

    fn start_bound(
        &self,
        request: BoundModelExecutionRequest,
    ) -> BoxFuture<'_, Result<StartedExecution, GatewayError>> {
        Box::pin(async move { self.start_bound_model_inner(request).await })
    }
}

impl AffinityLookupPort for DefaultExecutionService {
    fn lookup(
        &self,
        request: AffinityLookupRequest,
    ) -> BoxFuture<'_, Result<Option<AffinityLookupResult>, GatewayError>> {
        Box::pin(async move { self.lookup_affinity_inner(request).await })
    }
}

impl ClientKeyVerifier for DefaultExecutionService {
    fn verify_current_client_key<'a>(
        &'a self,
        plaintext: &'a str,
    ) -> BoxFuture<'a, Result<ClientApiKeyId, ClientAuthenticationError>> {
        Box::pin(async move {
            self.confirm_revision().await?;
            self.verify_client_key(plaintext)
        })
    }

    fn verify_client_key(
        &self,
        plaintext: &str,
    ) -> Result<ClientApiKeyId, ClientAuthenticationError> {
        self.authenticate_without_usage(plaintext)
            .map(|client| client.policy().key_id().clone())
    }
}

impl AccountProbe for DefaultExecutionService {
    fn probe(
        &self,
        request: AccountProbeRequest,
        snapshot: Option<Arc<crate::routing::RuntimeSnapshot>>,
    ) -> BoxFuture<'_, Result<AccountProbeResult, AccountProbeError>> {
        Box::pin(async move { self.probe_inner(request, snapshot).await })
    }
}

fn constant_time_equal(left: &str, right: &str) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.as_bytes()
        .iter()
        .zip(right.as_bytes())
        .fold(0_u8, |difference, (left, right)| {
            difference | (left ^ right)
        })
        == 0
}

fn unavailable_model_provider() -> GatewayError {
    GatewayError::new(
        GatewayErrorKind::NoAvailableProvider,
        "The requested model provider is unavailable.",
    )
}

async fn route_model(
    policy: &RequestPolicyContext,
    request: &PendingStartExecution,
    public_model: &PublicModelId,
    providers: &FrozenProviders,
    scope: &FrozenAccountScope,
    context: &mut RoutingContext,
) -> Result<PublicModelId, GatewayError> {
    let snapshot = request.client.snapshot();
    let platform = snapshot
        .plugin_target(public_model)
        .map_err(map_routing_error)?;
    let mut available = snapshot.available_providers(scope, context);
    available.retain(|kind| providers.get(kind).is_some());
    // 限定名和已解析的别名先锁定平台，其余请求可选当前授权范围内的执行器
    if let Some(kind) = platform {
        if !available.contains(kind)
            || !snapshot.catalog_model_allowed_for_scope(kind, public_model, scope)
        {
            return Err(unavailable_model_provider());
        }
        available.retain(|candidate| candidate == kind);
        context.required_provider = Some(kind.clone());
    }
    let decision = policy
        .route_model(request.operation.clone(), public_model.clone(), available)
        .await
        .map_err(|_| {
            GatewayError::new(GatewayErrorKind::Internal, "Model routing policy failed.")
        })?;
    match decision {
        ModelRouteDecision::Unhandled => Ok(public_model.clone()),
        ModelRouteDecision::Reject => Err(GatewayError::new(
            GatewayErrorKind::PolicyDenied,
            "Model routing policy rejected the request.",
        )),
        ModelRouteDecision::Route {
            provider: None,
            model: None,
        } => Err(GatewayError::new(
            GatewayErrorKind::Internal,
            "Model routing policy returned an empty target.",
        )),
        ModelRouteDecision::Route { provider, model } => {
            let outside_scope = || {
                GatewayError::new(
                    GatewayErrorKind::PolicyDenied,
                    "Model routing policy exceeded the frozen provider scope.",
                )
            };
            if let Some(provider) = provider {
                if context
                    .required_provider
                    .as_ref()
                    .is_some_and(|required| required != &provider)
                    || !scope.provider_kinds().contains(&provider)
                {
                    return Err(outside_scope());
                }
                context.required_provider = Some(provider);
            }
            let Some(model) = model else {
                return Ok(public_model.clone());
            };
            if platform.is_some()
                && snapshot.plugin_target(&model).map_err(map_routing_error)? != platform
            {
                return Err(outside_scope());
            }
            Ok(model)
        }
    }
}

fn restrict_model_execution_scope(
    parent_scope: &FrozenAccountScope,
    provider: Option<ProviderKind>,
    account: Option<&ProviderAccountId>,
    parent_account: Option<&ProviderAccountId>,
) -> Result<(Arc<FrozenAccountScope>, Option<ProviderKind>), GatewayError> {
    let mut account_scope = parent_scope.clone();
    if let Some(parent_account) = parent_account {
        if !parent_scope.allows(parent_account) {
            return Err(GatewayError::new(
                GatewayErrorKind::PolicyDenied,
                "Parent attempt account is outside the frozen account scope.",
            ));
        }
        if account == Some(parent_account) {
            return Err(GatewayError::new(
                GatewayErrorKind::PolicyDenied,
                "Nested execution cannot wait for the parent attempt account.",
            ));
        }
        account_scope = account_scope.excluding_account(parent_account.clone());
    }
    let required_provider = match account {
        Some(account) => {
            if !account_scope.allows(account) {
                return Err(GatewayError::new(
                    GatewayErrorKind::PolicyDenied,
                    "Model account is outside the frozen authorization scope.",
                ));
            }
            let account_provider = account_scope
                .account_provider(account)
                .cloned()
                .ok_or_else(|| {
                    GatewayError::new(
                        GatewayErrorKind::PolicyDenied,
                        "Model account is unavailable in the frozen snapshot.",
                    )
                })?;
            if provider
                .as_ref()
                .is_some_and(|provider| provider != &account_provider)
            {
                return Err(GatewayError::new(
                    GatewayErrorKind::PolicyDenied,
                    "Model provider and account do not match.",
                ));
            }
            Some(account_provider)
        }
        None => provider,
    };
    if required_provider
        .as_ref()
        .is_some_and(|provider| !account_scope.provider_kinds().contains(provider))
        || account_scope.provider_kinds().is_empty()
    {
        return Err(GatewayError::new(
            GatewayErrorKind::PolicyDenied,
            "Model provider is outside the frozen authorization scope.",
        ));
    }
    Ok((Arc::new(account_scope), required_provider))
}

fn native_policy(
    snapshot: &RuntimeSnapshot,
    authentication: &ClientAuthenticationRequest,
) -> Result<ClientPolicy, ClientAuthenticationError> {
    let plaintext = authentication
        .native_bearer()
        .ok_or(ClientAuthenticationError::InvalidKey)?
        .expose_for_auth();
    snapshot
        .client_policies()
        .filter(|policy| constant_time_equal(plaintext, policy.plaintext_key().expose_for_auth()))
        .find(|policy| policy.authorize().is_ok())
        .cloned()
        .ok_or(ClientAuthenticationError::InvalidKey)
}

fn attach_continuation_session_state(operation: &mut Operation, pin: &NativeContinuationPin) {
    let Some(state) = pin.session_state() else {
        return;
    };
    if state.provider() != pin.provider().as_str()
        || operation.provider_session_state(state.provider()).is_some()
    {
        return;
    }
    operation.set_provider_session_state(state.clone());
}
