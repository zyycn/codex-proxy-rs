//! Codex 的 `gateway-core` Provider adapter

use std::collections::BTreeSet;
use std::fmt;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bytes::Bytes;
use futures::{StreamExt, future::BoxFuture};
use gateway_core::account::{AccountAffinity, AccountFeedbackStats, ProviderAccount};
use gateway_core::engine::continuation::{ContinuationBinding, NativeContinuationScope};
use gateway_core::engine::middleware::MiddlewareHeader;
use gateway_core::engine::provider::{
    ContinuationRequestObservation, EventStream, Provider, ProviderCallMetadata, ProviderRequest,
    ProviderRequestObservation, ProviderSelectionObservation, ProviderStream,
};
use gateway_core::engine::upstream_adapter::UpstreamAdapterSelection;
use gateway_core::engine::{
    AttemptContext, AttemptTransport, ClientReplayTrigger, ContinuationAttempt,
};
use gateway_core::error::{
    ClientVisibleUpstreamError, ClientVisibleUpstreamResponse, ContinuationFailure,
    ContinuationRecoveryDisposition, OpaqueUpstreamValue, ProviderConnectionObservation,
    ProviderDiagnostic, ProviderError, ProviderErrorKind, RawUpstreamError,
};
use gateway_core::event::{
    FinishReason, GatewayEvent, ProtocolWireEvent, ProviderEvent, ProviderResponseHeader,
    ProviderResponseMetadata, ProviderResponseObservation, ProviderResponseTimings, ResponseMeta,
    UpstreamHttpVersion, WebSocketPoolKind,
};
use gateway_core::lifecycle::CancellationToken;
use gateway_core::operation::{
    CapabilityRequirements, GenerateRequest, ImageRequest, ImageRequestKind, Operation,
    OperationKind, ProviderSessionState, StandaloneSearchRequest,
};
use gateway_core::provider_ports::ProviderSessionAffinityKey;
use gateway_core::routing::{
    ModelCapabilities, ModelPresentation, ProviderCandidate, ProviderCatalogGeneration,
    ProviderKind, ProviderModelCapabilities, UpstreamModelId,
};
use gateway_core::task::{
    DaemonRestartPolicy, DaemonTask, ScheduledTask, WorkerContribution, WorkerCycleContext,
    WorkerDefinitionError, WorkerId, WorkerKind, WorkerLeaseRequest, WorkerRegistration,
    WorkerRunnable, WorkerSchedule, WorkerTaskError,
};
use gateway_core::upstream::{UpstreamSendState, UpstreamTransport};
use gateway_protocol::openai::events::{parse_rate_limit_headers, rate_limits_to_header_pairs};
use gateway_protocol::openai::{CodexGuardianRole, OPENAI_PROTOCOL, codex_guardian_role};
use reqwest::{Client, header::HeaderValue};
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use url::Url;
use uuid::Uuid;

use crate::billing::normalize_service_tier;
use crate::credential::{
    CodexAccountFailure, CodexCredentialCatalogService, CodexCredentialLease,
    CodexCredentialQuotaService, CodexCredentialRefreshOutcome, CodexCredentialRefreshService,
    CodexCredentialRepository, CodexCredentialSelector, CodexCyberPolicyScope,
    CodexQuotaRefreshPolicy, CodexSessionAffinity, CredentialSelectionError, RuntimeCodexCookie,
    SelectCodexCredential, SelectCodexProviderEndpointCredential, derive_cache_preference,
    derive_codex_cyber_policy_session_key, derive_codex_endpoint_session_affinity,
    derive_codex_session_affinity, derive_codex_transport_key,
    derive_endpoint_affinity_with_headers, derive_live_session_affinity,
    derive_previous_response_id_hash, derive_turn_alias,
};
use crate::profile::{APPCAST_POLL_INTERVAL, CodexDesktopReleaseService, CodexWireProfileState};
use crate::request_identity::{account_session_with_headers, turn_id_with_headers};
use crate::session_transport::CodexSessionTransportRecovery;
use crate::transport::canonical::{
    CodexCanonicalDecoder, CodexCanonicalError, CodexCanonicalOutcome,
};
use crate::transport::catalog::{
    CodexCatalogCapabilityEvidence, CodexCatalogModel, CodexCatalogVisibility,
};
use crate::transport::diagnostics::{
    CodexFailureCategory, CodexUpstreamFailure, CodexUpstreamSendPhase,
};
use crate::transport::protocol::responses::{
    CodexResponsesRequest, PreviousResponseScope, ResponseEventSignals, TransportRequirement,
    WebSocketRequirement, fast_policy_tier, transport_requirement,
};
use crate::transport::request::{
    CodexRequestEncodeError, RequestAccountScope, align_structured_location_fields,
    apply_codex_request_country, encode_generate_payload, scope_request_to_account,
};
use crate::transport::session::CodexSessionIdentity;
use crate::transport::websocket::{
    CodexWebSocketExchangeError, PreviousResponseUnavailableReason, WEBSOCKET_CLOSE_MESSAGE_TOO_BIG,
};
use crate::transport::{
    CODEX_ALPHA_SEARCH_PATH, CODEX_IMAGE_EDITS_PATH, CODEX_IMAGE_GENERATIONS_PATH,
    CODEX_REALTIME_CALLS_PATH, CODEX_RESPONSES_PATH, CodexAccountSelectionTelemetry,
    CodexBackendClient, CodexBackendJsonResponse, CodexBackendStreamingResponse,
    CodexBackendTransport, CodexClientError, CodexRateLimitUpdates, CodexRequestContext,
    CodexResponseMetadata, CodexResponseMetadataUpdates, CodexTransportMetrics,
    CodexUpstreamDiagnostics, CodexWebSocketPool, endpoint_url,
};

mod chat;
mod execution;
mod failure;
mod guardian;
mod live;
mod messages;
mod observation;
mod upstream_adapter;
pub(crate) mod workers;
pub(crate) use live::{CodexLiveGateway, CodexLiveRegistry};

use execution::*;
#[doc(hidden)]
pub use failure::openai_failure_affects_account_score;
use failure::*;
use observation::*;

const PROVIDER_NAME: &str = "openai";
const HTTP_SSE_TRANSPORT: &str = "http_sse";
const HTTP_JSON_TRANSPORT: &str = "http_json";
const WEBSOCKET_TRANSPORT: &str = "websocket";
const MAX_COOKIE_HEADER_BYTES: usize = 16 * 1024;
// 额度拒绝后的 usage 补查自身执行时长上限；结算等待的随机延迟见 jitter 模块
const QUOTA_FAILURE_REFRESH_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexProviderTransport {
    HttpOnly,
    PreferWebSocket,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CodexProviderConfigError {
    #[error("Codex provider URL is invalid")]
    InvalidBaseUrl,
}

#[derive(Clone)]
pub struct CodexProvider {
    selector: Arc<CodexCredentialSelector>,
    catalog: Arc<CodexCredentialCatalogService>,
    quota: Arc<CodexCredentialQuotaService>,
    account_feedback: Arc<AccountFeedbackStats>,
    client: CodexBackendClient,
    responses_url: Url,
    image_generations_url: Url,
    image_edits_url: Url,
    search_url: Url,
    live_calls_url: Url,
    session_identity: Option<CodexSessionIdentity>,
    session_transport_recovery: CodexSessionTransportRecovery,
    guardian_routing: guardian::GuardianRouting,
    stream_max_retries: u32,
    live_registry: Arc<CodexLiveRegistry>,
    live_gateway: Option<Arc<CodexLiveGateway>>,
}

struct PreparedGenerateRequest {
    upstream: CodexResponsesRequest,
    previous_session: Option<OpenAiSessionState>,
    continuation_requested: bool,
    session_affinity: Option<CodexSessionAffinity>,
    cyber_policy_session_key: Option<ProviderSessionAffinityKey>,
}

impl PreparedGenerateRequest {
    fn checked_native_continuation_scope(
        &self,
        context: &AttemptContext,
        direct_model: bool,
    ) -> Result<PreviousResponseScope, ProviderError> {
        if self.continuation_requested
            && !guardian::continuation_model_matches(
                self.previous_session
                    .as_ref()
                    .and_then(|state| state.reviewer_model.as_deref()),
                self.upstream.model(),
                direct_model,
            )
        {
            return Err(continuation_replay_required_error("review_model_changed"));
        }
        let pin = context.continuation().and_then(ContinuationBinding::pinned);
        let scope = match self
            .previous_session
            .as_ref()
            .map(|state| state.continuation_scope)
        {
            Some(OpenAiContinuationScope::Persisted) => PreviousResponseScope::Persisted,
            Some(OpenAiContinuationScope::ConnectionLocal) => {
                PreviousResponseScope::ConnectionLocal
            }
            Some(OpenAiContinuationScope::ReplayRequired) => PreviousResponseScope::ExternalUnknown,
            None => match pin.map(|pin| pin.scope()) {
                Some(NativeContinuationScope::Persisted) => PreviousResponseScope::Persisted,
                Some(NativeContinuationScope::ConnectionLocal) => {
                    PreviousResponseScope::ConnectionLocal
                }
                None => PreviousResponseScope::ExternalUnknown,
            },
        };
        // 已知不能脱离原连接的重放必须在选号前拒绝，避免失败请求先改写共享绑定
        // Native 仍交给连接池核对原连接；此处不推测连接是否存活或上游状态是否可用
        if pin.is_some()
            && matches!(
                context.continuation_attempt(),
                ContinuationAttempt::ReplayOwner | ContinuationAttempt::ReplayAny
            )
            && scope == PreviousResponseScope::ConnectionLocal
        {
            tracing::warn!(
                request_id = context.request_id().as_str(),
                attempt_index = context.attempt_index().get(),
                continuation_scope = "connection_local",
                continuation_attempt = context.continuation_attempt().as_str(),
                continuation_recovery_disposition = "client_replay_required",
                continuation_recovery_action = "stop_proxy_recovery",
                "OpenAI connection-local continuation replay was rejected before send"
            );
            return Err(continuation_replay_required_error("scope_unavailable"));
        }
        Ok(scope)
    }
}

struct SelectedGenerate {
    lease: CodexCredentialLease,
    account_selection_wait_ms: u64,
    frozen_requirements: CapabilityRequirements,
    direct_model: bool,
}

impl CodexProvider {
    fn prepare_generate_request(
        &self,
        generate: &GenerateRequest,
        mut upstream: CodexResponsesRequest,
        context: &AttemptContext,
    ) -> PreparedGenerateRequest {
        let previous_session = decode_openai_session_state(generate);
        let continuation_requested = generate.native_continuation_requested();
        if let Some(conversation_id) = previous_session
            .as_ref()
            .and_then(|state| state.conversation_id.as_ref())
        {
            upstream.local_conversation_id = Some(conversation_id.clone());
        }
        if let Some(identity) = &self.session_identity {
            identity.prepare_local_conversation(&mut upstream);
        }
        let session_affinity =
            derive_codex_session_affinity(&upstream, context.client_api_key_ref());
        let cyber_policy_session_key =
            derive_codex_cyber_policy_session_key(&upstream, context.client_api_key_ref());
        PreparedGenerateRequest {
            upstream,
            previous_session,
            continuation_requested,
            session_affinity,
            cyber_policy_session_key,
        }
    }

    async fn remember_generate_turn(
        &self,
        generate: &GenerateRequest,
        headers: &[MiddlewareHeader],
        context: &AttemptContext,
        affinity: Option<&CodexSessionAffinity>,
    ) -> Result<(), ProviderError> {
        if context.is_diagnostic_required_account() {
            return Ok(());
        }
        if let Some(affinity) = affinity
            && let Some(turn) = turn_id_with_headers(
                generate.protocol_payload().body(),
                generate.protocol_payload().context(),
                headers,
            )
            .and_then(|turn| derive_turn_alias(&turn, context.client_api_key_ref()))
        {
            self.selector
                .remember_turn(
                    &turn,
                    affinity,
                    context.account_selection_policy().session_affinity_ttl(),
                )
                .await
                .map_err(map_selection_error)?;
        }
        Ok(())
    }

    fn client_for_request(
        &self,
        context: &AttemptContext,
        account: &ProviderAccount,
    ) -> Result<CodexBackendClient, ProviderError> {
        let mut client = self.client.clone();
        client.peer_route = context
            .extension_scope()
            .peer_route()
            .filter(|_| self.selector.is_peer(account))
            .cloned();
        let profile = match context.request_profile() {
            None => self.client.profile_state().snapshot(),
            Some(profile) => serde_json::from_value::<crate::profile::CodexWireProfile>(
                Value::Object(profile.expose_to_provider().clone()),
            )
            .map_err(|error: serde_json::Error| {
                let diagnostic = ProviderDiagnostic::new(format!(
                    "OpenAI request profile decoding failed: {:?}, line={}, column={}",
                    error.classify(),
                    error.line(),
                    error.column(),
                ))
                .with_classification("prepare", "request_profile_decode_failed");
                provider_error(ProviderErrorKind::Protocol, UpstreamSendState::NotSent)
                    .with_diagnostic(diagnostic)
            })?,
        };
        client = client.with_websocket_settings(*context.openai_websocket_pool());
        Ok(client
            .with_request_profile(profile.with_request_settings(context.openai_request_settings())))
    }

    // Provider 构造集中装配独立领域服务和透明传输依赖，拆分参数会模糊所有权
    #[expect(clippy::too_many_arguments)]
    pub fn new(
        selector: Arc<CodexCredentialSelector>,
        catalog: Arc<CodexCredentialCatalogService>,
        quota: Arc<CodexCredentialQuotaService>,
        account_feedback: Arc<AccountFeedbackStats>,
        http: Client,
        profile: CodexWireProfileState,
        base_url: String,
        websocket_pool: Arc<CodexWebSocketPool>,
        stream_max_retries: u32,
    ) -> Result<Self, CodexProviderConfigError> {
        let responses_url = Url::parse(&endpoint_url(&base_url, CODEX_RESPONSES_PATH))
            .map_err(|_| CodexProviderConfigError::InvalidBaseUrl)?;
        let image_generations_url =
            Url::parse(&endpoint_url(&base_url, CODEX_IMAGE_GENERATIONS_PATH))
                .map_err(|_| CodexProviderConfigError::InvalidBaseUrl)?;
        let image_edits_url = Url::parse(&endpoint_url(&base_url, CODEX_IMAGE_EDITS_PATH))
            .map_err(|_| CodexProviderConfigError::InvalidBaseUrl)?;
        let search_url = Url::parse(&endpoint_url(&base_url, CODEX_ALPHA_SEARCH_PATH))
            .map_err(|_| CodexProviderConfigError::InvalidBaseUrl)?;
        let live_calls_url = Url::parse(&endpoint_url(&base_url, CODEX_REALTIME_CALLS_PATH))
            .map_err(|_| CodexProviderConfigError::InvalidBaseUrl)?;
        let client =
            CodexBackendClient::new(http, base_url, profile).with_websocket_pool(websocket_pool);
        Ok(Self {
            selector,
            catalog,
            quota,
            account_feedback,
            client,
            responses_url,
            image_generations_url,
            image_edits_url,
            search_url,
            live_calls_url,
            session_identity: None,
            session_transport_recovery: CodexSessionTransportRecovery::default(),
            guardian_routing: guardian::GuardianRouting::default(),
            stream_max_retries,
            live_registry: Arc::new(CodexLiveRegistry::default()),
            live_gateway: None,
        })
    }

    #[must_use]
    pub(crate) fn with_timezone(
        mut self,
        timezone: gateway_core::time::DeploymentTimeZone,
    ) -> Self {
        self.client = self.client.with_timezone(timezone);
        self
    }

    pub(crate) fn with_session_identity(mut self, identity: CodexSessionIdentity) -> Self {
        self.session_identity = Some(identity);
        self
    }

    /// 绑定 Live 语音支持：call 注册表 + 账号级 sideband 网关。
    /// 需要凭据仓库句柄；未绑定时不暴露 sideband 与 hangup 能力。
    pub(crate) fn with_live_support(mut self, repository: CodexCredentialRepository) -> Self {
        let gateway = Arc::new(CodexLiveGateway::new(
            Arc::clone(&self.live_registry),
            repository,
            self.client.clone(),
        ));
        self.live_gateway = Some(gateway);
        self
    }
}

impl fmt::Debug for CodexProvider {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CodexProvider")
            .field("selector", &"<account-selector>")
            .field("catalog", &"<ttl-catalog>")
            .finish()
    }
}

#[async_trait]
impl Provider for CodexProvider {
    fn is_direct_account(&self, authentication_kind: &str) -> bool {
        crate::credential::is_direct_account_kind(authentication_kind)
    }

    fn direct_account_model(
        &self,
        model: &gateway_core::routing::PublicModelId,
        operation: &Operation,
        previous: Option<&ProviderSessionState>,
        settings: &gateway_core::settings::SettingsValues,
    ) -> Option<UpstreamModelId> {
        guardian::review_model(
            settings
                .openai_request_settings()
                .oauth_guardian_review_model,
            model,
            operation,
            previous,
        )
    }

    async fn allows_direct_model_scope(
        &self,
        operation: &Operation,
        client_key: &gateway_core::policy::ClientApiKeyId,
        scope: &gateway_core::routing::FrozenAccountScope,
        policy: gateway_core::account::AccountSelectionPolicy,
    ) -> Result<bool, ProviderError> {
        let Operation::Generate(generate) = operation else {
            return Ok(true);
        };
        // SIWC 也是直连账号，但专用审核模型只接受 Codex OAuth
        let supports_review = |id: &gateway_core::account::ProviderAccountId| {
            scope
                .directory()
                .account(id)
                .and_then(|account| account.direct_authentication_kind())
                == Some(crate::credential::CODEX_AUTHENTICATION_KIND_OAUTH)
        };
        if !scope.allowed_account_ids().any(supports_review) {
            return Ok(false);
        }
        let payload = generate.protocol_payload();
        if policy.account_affinity() != AccountAffinity::Strict
            || !crate::request_identity::follows_session_with_headers(
                payload.body(),
                payload.context(),
                &[],
            )
        {
            return Ok(true);
        }
        let session = account_session_with_headers(payload.body(), payload.context(), &[]);
        let Some(affinity) =
            crate::credential::root_session_affinity(session.as_deref(), client_key)
        else {
            return Ok(true);
        };
        let binding = self
            .selector
            .lookup_session_affinity(affinity.key())
            .await
            .map_err(map_selection_error)?;
        Ok(binding.is_none_or(|binding| {
            scope.allows(binding.account_id()) && supports_review(binding.account_id())
        }))
    }

    fn compile_privacy_policy(
        &self,
        policy: &gateway_core::settings::privacy::CodexPrivacyPolicy,
    ) -> Result<
        Arc<dyn gateway_core::settings::privacy::CompiledPrivacyPolicy>,
        gateway_core::settings::privacy::PrivacyError,
    > {
        crate::transport::privacy::compile(policy)
    }

    fn resolve_request_profile(
        &self,
        configuration: &gateway_core::account::OpaqueProviderData,
    ) -> Result<gateway_core::account::OpaqueProviderData, ProviderError> {
        let selection = crate::profile::identity::RequestProfileSelection::parse(configuration)
            .map_err(|error| {
                provider_error(
                    ProviderErrorKind::InvalidRequest,
                    UpstreamSendState::NotSent,
                )
                .with_diagnostic(profile_diagnostic(&error))
            })?;
        let profile = selection
            .resolve(self.client.profile_state())
            .map_err(|error| {
                provider_error(ProviderErrorKind::Unavailable, UpstreamSendState::NotSent)
                    .with_diagnostic(profile_diagnostic(&error))
            })?;
        crate::profile::selection::object(&profile).map_err(|error| {
            provider_error(ProviderErrorKind::Protocol, UpstreamSendState::NotSent)
                .with_diagnostic(profile_diagnostic(&error))
        })
    }

    fn name(&self) -> &'static str {
        PROVIDER_NAME
    }

    fn live_gateway(&self) -> Option<Arc<dyn gateway_core::live::LiveGateway>> {
        self.live_gateway
            .clone()
            .map(|gateway| gateway as Arc<dyn gateway_core::live::LiveGateway>)
    }

    fn catalog_generation(&self) -> ProviderCatalogGeneration {
        self.catalog.catalog_generation()
    }

    fn recovered_session_transport(
        &self,
        transport: &UpstreamTransport,
    ) -> Option<UpstreamTransport> {
        match transport.as_str() {
            HTTP_SSE_TRANSPORT => UpstreamTransport::new(WEBSOCKET_TRANSPORT).ok(),
            _ => None,
        }
    }

    fn request_observation(
        &self,
        operation: &Operation,
        client_api_key_id: &gateway_core::policy::ClientApiKeyId,
    ) -> ProviderRequestObservation {
        let Operation::Generate(request) = operation else {
            let affinity = match operation {
                Operation::Search(request) => derive_codex_endpoint_session_affinity(
                    request.payload(),
                    client_api_key_id,
                    "id",
                ),
                Operation::GenerateImage(request) => derive_codex_endpoint_session_affinity(
                    request.payload(),
                    client_api_key_id,
                    "session_id",
                ),
                _ => None,
            };
            return ProviderRequestObservation {
                requested_model: match operation {
                    Operation::Search(request) => {
                        observation::endpoint_requested_model(request.payload())
                    }
                    Operation::GenerateImage(request) => {
                        observation::endpoint_requested_model(request.payload())
                    }
                    Operation::CountTokens(request) => {
                        observation::endpoint_requested_model(request.payload())
                    }
                    _ => None,
                },
                continuation: ContinuationRequestObservation {
                    affinity_hash: affinity.map(|affinity| affinity.persistence_hash().to_owned()),
                    ..Default::default()
                },
                ..Default::default()
            };
        };
        let Ok(encoded) = encode_generate_payload(request, "observability", || false) else {
            return ProviderRequestObservation::default();
        };
        let previous_reasoning_effort_override = request
            .provider_session_state(PROVIDER_NAME)
            .filter(|state| state.extension_owner().is_none())
            .and_then(|_| decode_openai_session_state(request))
            .and_then(|state| state.reasoning_effort_override)
            .as_ref()
            .and_then(gateway_protocol::openai::codex::reasoning_effort_text);
        let previous_response_id = encoded.previous_response_id();
        let continuation = ContinuationRequestObservation {
            affinity_hash: derive_codex_session_affinity(&encoded, client_api_key_id)
                .map(|affinity| affinity.persistence_hash().to_owned()),
            previous_response_id_hash: previous_response_id.map(|response_id| {
                derive_previous_response_id_hash(response_id, client_api_key_id)
            }),
            requested: previous_response_id.is_some(),
        };
        ProviderRequestObservation {
            requested_model: None,
            previous_reasoning_effort_override,
            continuation,
        }
    }

    fn model_catalog_is_exhaustive(&self) -> bool {
        false
    }

    async fn query_model_capabilities(
        &self,
    ) -> Result<Vec<ProviderModelCapabilities>, ProviderError> {
        // 能力发现读取已发布事实；冷启动和配置失效由 Provider 后台任务重建目录
        let snapshot = self
            .catalog
            .cached()
            .map_err(|_| {
                provider_error(ProviderErrorKind::Unavailable, UpstreamSendState::NotSent)
            })?
            .ok_or_else(|| {
                provider_error(ProviderErrorKind::Unavailable, UpstreamSendState::NotSent)
            })?;
        let mut accounts = snapshot.model_catalog_accounts();
        let mut daybreak = snapshot.daybreak_tiers();
        Ok(snapshot
            .models()
            .iter()
            .map(|model| {
                let tiers = daybreak
                    .remove(model.request_model().as_str())
                    .unwrap_or_default();
                compile_model_capabilities(model, tiers).with_catalog_accounts(
                    accounts
                        .remove(model.request_model().as_str())
                        .unwrap_or_default(),
                )
            })
            .collect())
    }

    async fn query_client_model_catalog(
        &self,
        _client_api_key_id: &gateway_core::policy::ClientApiKeyId,
        scope: &gateway_core::account::scope::FrozenAccountScope,
        protocol: &str,
        _client_version: &str,
        _peer_route: Option<&reqwest::header::HeaderValue>,
        has_upstream_adapters: bool,
    ) -> Result<
        Option<Vec<gateway_core::routing::ProviderModelDescriptor>>,
        gateway_core::routing::ProviderCatalogUnavailable,
    > {
        if !matches!(
            protocol,
            gateway_protocol::openai::OPENAI_PROTOCOL
                | gateway_protocol::anthropic::ANTHROPIC_PROTOCOL
        ) {
            return Ok(None);
        }
        self.catalog
            .client_model_catalog(scope, protocol, has_upstream_adapters)
            .await
            .map(Some)
            .map_err(|_| gateway_core::routing::ProviderCatalogUnavailable)
    }

    async fn execute(
        self: Arc<Self>,
        request: ProviderRequest,
        context: AttemptContext,
    ) -> Result<ProviderStream, ProviderError> {
        if request.candidate().provider().as_str() != PROVIDER_NAME {
            return Err(provider_error(
                ProviderErrorKind::InvalidRequest,
                UpstreamSendState::NotSent,
            ));
        }
        let candidate = request.candidate();
        if context.cancellation().is_cancelled() {
            return Err(provider_error(
                ProviderErrorKind::Cancelled,
                UpstreamSendState::NotSent,
            ));
        }
        if context.deadline().is_elapsed() {
            return Err(provider_error(
                ProviderErrorKind::Timeout,
                UpstreamSendState::NotSent,
            ));
        }
        if let Operation::GenerateImage(image) = request.operation() {
            return self.execute_image(image, candidate, context).await;
        }
        if let Operation::Search(search) = request.operation() {
            return self.execute_search(search, candidate, context).await;
        }
        if let Operation::CountTokens(count) = request.operation() {
            return self.execute_count_tokens(count, candidate, context).await;
        }
        if let Operation::ProviderHttp(request) = request.operation() {
            return self
                .execute_live_call(request.clone(), candidate.upstream_model(), context)
                .await;
        }
        let Operation::Generate(generate) = request.operation() else {
            return Err(provider_error(
                ProviderErrorKind::Unsupported,
                UpstreamSendState::NotSent,
            ));
        };
        let Some(upstream_model) = candidate.upstream_model() else {
            return Err(provider_error(
                ProviderErrorKind::Protocol,
                UpstreamSendState::NotSent,
            ));
        };
        let adapter = context.upstream_adapter(candidate.provider(), upstream_model)?;
        let adapted = matches!(adapter, UpstreamAdapterSelection::Adapter(_));
        if !adapted
            && generate
                .provider_session_state(PROVIDER_NAME)
                .is_some_and(|state| state.extension_owner().is_some())
        {
            return Err(continuation_replay_required_error("scope_unavailable"));
        }
        // 跨协议转换必须在选号后执行；选号前只按各自协议读取明确会话身份
        let upstream = (generate.protocol_payload().protocol() == OPENAI_PROTOCOL)
            .then(|| encode_generate_payload(generate, upstream_model.as_str(), || false))
            .transpose()
            .map_err(map_request_error)?;
        // 固定调度约束：Guardian 分类先于选号，不能随原生/适配器发送路径改变
        // 复用编码器的权威 metadata 解析，但只为原生路径准备续接与传输状态
        let guardian = upstream
            .as_ref()
            .is_some_and(CodexResponsesRequest::is_guardian);
        let adapter_affinity = upstream.as_ref().filter(|_| adapted).map(|request| {
            (
                derive_codex_session_affinity(request, context.client_api_key_ref()),
                derive_codex_cyber_policy_session_key(request, context.client_api_key_ref()),
                WebSocketRequirement::Optional,
            )
        });
        let direct_model = candidate.requires_direct_authentication();
        let preselection = upstream
            .filter(|_| !adapted)
            .map(|upstream| self.prepare_generate_request(generate, upstream, &context));
        if let Some(prepared) = preselection.as_ref() {
            prepared.checked_native_continuation_scope(&context, direct_model)?;
        }
        let cache_preference = preselection
            .as_ref()
            .filter(|prepared| {
                prepared.session_affinity.is_none()
                    && prepared.previous_session.is_none()
                    && context.account_selection_policy().account_affinity()
                        != AccountAffinity::Relaxed
                    && context.continuation_attempt() == ContinuationAttempt::None
                    && !guardian
            })
            .and_then(|prepared| {
                derive_cache_preference(&prepared.upstream, context.client_api_key_ref())
            });
        let (selection_session_affinity, selection_cyber_policy_key, websocket_requirement) =
            preselection.map_or(adapter_affinity.unwrap_or((None, None, WebSocketRequirement::Optional)), |prepared| {
                let websocket_requirement = if context.continuation_attempt() == ContinuationAttempt::Native
                    && (prepared.previous_session.as_ref().is_some_and(|state| {
                        state.continuation_scope == OpenAiContinuationScope::ConnectionLocal
                    }) || matches!(context.continuation(), Some(ContinuationBinding::Pinned(binding))
                        if binding.scope() == NativeContinuationScope::ConnectionLocal))
                {
                    WebSocketRequirement::Required
                } else {
                    WebSocketRequirement::for_request(&prepared.upstream)
                };
                (
                    prepared.session_affinity,
                    prepared.cyber_policy_session_key,
                    websocket_requirement,
                )
            });
        if let ContinuationAttempt::RotateForClientReplay(trigger) = context.continuation_attempt()
            && (selection_session_affinity.is_none()
                || (trigger == ClientReplayTrigger::UpstreamCapacity
                    && context.account_selection_policy().account_affinity()
                        == AccountAffinity::Relaxed))
        {
            // 上游过载时宽松亲和无法固定替代账号；本地排队超时则可按实时空位调度完整请求
            return Err(provider_error(
                ProviderErrorKind::NoEligibleAccount,
                UpstreamSendState::NotSent,
            ));
        }
        let payload = generate.protocol_payload();
        // Chat 转换保留入站会话头，正文中的 Responses 专用字段不会进入转换结果
        let protocol_affinity = if !adapted
            && payload.protocol() == gateway_protocol::chat_completions::CHAT_PROTOCOL
        {
            crate::credential::session_affinity_with_headers(
                &Map::new(),
                payload.context(),
                &[],
                context.client_api_key_ref(),
            )
        } else {
            crate::credential::derive_messages_session_affinity(
                payload,
                &[],
                context.client_api_key_ref(),
            )
        };
        let account_affinity = selection_session_affinity
            .as_ref()
            .or(cache_preference.as_ref())
            .or(protocol_affinity.as_ref());
        let selection_started_at = Instant::now();
        let selection = async {
            self.selector
                .select_generation(
                    &SelectCodexCredential {
                        protocol: generate.protocol_payload().protocol(),
                        upstream_model: upstream_model.as_str(),
                        request_url: &self.responses_url,
                        attempt: &context,
                        session_affinity_key: account_affinity.map(CodexSessionAffinity::key),
                    },
                    crate::credential::GenerationConstraints {
                        cyber_policy_session_key: selection_cyber_policy_key.as_ref(),
                        session_affinity: account_affinity,
                        websocket_requirement,
                        guardian,
                        daybreak: generate.daybreak(),
                    },
                )
                .await
                .map_err(|error| {
                    let can_request_replay = matches!(
                        error,
                        CredentialSelectionError::QueueRejected(
                            gateway_core::concurrency::QueueRejection::Timeout
                        )
                    ) && context.continuation_attempt()
                        == ContinuationAttempt::Native
                        && !adapted
                        && selection_session_affinity.is_some();
                    let error = map_selection_error(error);
                    if can_request_replay {
                        error.with_continuation_recovery_disposition(
                            ContinuationRecoveryDisposition::ClientReplayRequired,
                        )
                    } else {
                        error
                    }
                })
        };
        // 恢复期间排队也消耗启动窗口；只包住选账号，不限制业务响应时长
        let lease = if let Some(remaining) = context.connection_budget().startup_remaining() {
            tokio::time::timeout(remaining, selection)
                .await
                .map_err(|_| {
                    provider_error(ProviderErrorKind::Timeout, UpstreamSendState::NotSent)
                })??
        } else {
            selection.await?
        };
        let account_selection_wait_ms =
            u64::try_from(selection_started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        // 账号可能在快照编译后轮换认证方式，发送专用审核目标前复核实际凭据
        if direct_model
            && lease.account().authentication_kind()
                != crate::credential::CODEX_AUTHENTICATION_KIND_OAUTH
        {
            return Err(map_selection_error(
                CredentialSelectionError::NoEligibleCredential,
            ));
        }
        if matches!(
            context.continuation_attempt(),
            ContinuationAttempt::RotateForClientReplay(_)
        ) {
            // Core 已确认允许换号；选号器迁移共享绑定后，完整历史仍须由客户端提供
            // 不将旧账号的 previous_response_id 或增量输入发送给替代账号
            lease.release().await.map_err(map_selection_error)?;
            return Err(continuation_replay_required_error("account_rotated"));
        }
        let adapter = context.upstream_adapter_for_account(
            candidate.provider(),
            upstream_model,
            lease.account_id(),
        )?;
        if adapter.is_some() {
            // 适配器自行解释业务改写，宿主轮次关联只使用本次选号已确认的会话
            self.remember_generate_turn(
                generate,
                &[],
                &context,
                selection_session_affinity.as_ref(),
            )
            .await?;
        }
        let provider_kind = ProviderKind::new(PROVIDER_NAME)
            .map_err(|_| provider_error(ProviderErrorKind::Protocol, UpstreamSendState::NotSent))?;
        let account_id = lease.account_id().clone();
        // 账号确定后再判断强制档位，避免借用其他账号的同名模型；attempt 可以继续改写正文
        let mut operation = Operation::Generate(generate.clone());
        if payload.protocol() == OPENAI_PROTOCOL
            && !(adapter.is_none()
                && matches!(
                    lease.authentication(),
                    crate::credential::CodexRuntimeAuthentication::OAuth(_)
                )
                && codex_guardian_role(payload.body(), payload.context())
                    == Some(CodexGuardianRole::Housekeeper))
            && let Some(tier) = fast_policy_tier(
                context.fast_mode_for_account(lease.account_id(), upstream_model.as_str()),
                payload.body().get("service_tier").and_then(Value::as_str),
                |tier| lease.advertises_tier(upstream_model, tier),
            )
        {
            let invalid = || {
                provider_error(
                    ProviderErrorKind::InvalidRequest,
                    UpstreamSendState::NotSent,
                )
            };
            let mut body = payload.body().clone();
            body.insert("service_tier".into(), Value::String(tier.into()));
            let wire = serde_json::to_vec(&body).map_err(|_| invalid())?;
            operation = operation
                .replace_middleware_wire(OPENAI_PROTOCOL, wire.into())
                .map_err(|_| invalid())?;
        }
        let frozen_requirements = operation.capability_requirements();
        let provider = Arc::clone(&self);
        let terminal_context = context.clone();
        let terminal_model = upstream_model.clone();
        context
            .execute_middleware(
                operation,
                provider_kind,
                Some(upstream_model.as_str().to_owned()),
                account_id,
                Box::new(move |operation, middleware_headers| {
                    Box::pin(async move {
                        if let Some(adapter) = adapter {
                            return provider.execute_upstream_adapter(
                                operation,
                                middleware_headers,
                                terminal_model,
                                terminal_context,
                                lease,
                                account_selection_wait_ms,
                                frozen_requirements,
                                adapter,
                            );
                        }
                        provider
                            .execute_selected_protocol_generate(
                                operation,
                                middleware_headers,
                                terminal_model,
                                terminal_context,
                                SelectedGenerate {
                                    lease,
                                    account_selection_wait_ms,
                                    frozen_requirements,
                                    direct_model,
                                },
                            )
                            .await
                    })
                }),
            )
            .await
    }
}

impl CodexProvider {
    async fn execute_selected_generate(
        self: Arc<Self>,
        operation: Operation,
        mut middleware_headers: Vec<MiddlewareHeader>,
        upstream_model: UpstreamModelId,
        context: AttemptContext,
        selected: SelectedGenerate,
    ) -> Result<ProviderStream, ProviderError> {
        let SelectedGenerate {
            mut lease,
            account_selection_wait_ms,
            frozen_requirements,
            direct_model,
        } = selected;
        let Operation::Generate(generate) = operation else {
            return Err(provider_error(
                ProviderErrorKind::Protocol,
                UpstreamSendState::NotSent,
            ));
        };
        if generate.protocol_payload().protocol() != OPENAI_PROTOCOL
            || generate.wire_capability_requirements() != frozen_requirements
        {
            return Err(provider_error(
                ProviderErrorKind::InvalidRequest,
                UpstreamSendState::NotSent,
            ));
        }
        crate::transport::diagnostics::evidence::record_request(
            &context.trace(),
            "provider.request.input",
            generate.protocol_payload().body(),
            "provider_input",
            None,
        );
        let mut upstream = encode_generate_payload(&generate, upstream_model.as_str(), || {
            lease.should_replace_none_with_low(&upstream_model)
        })
        .map_err(map_request_error)?;
        upstream.client_account_follow_only = crate::request_identity::follows_session_with_headers(
            generate.protocol_payload().body(),
            generate.protocol_payload().context(),
            &middleware_headers,
        );
        upstream.client_account_session_id = account_session_with_headers(
            generate.protocol_payload().body(),
            generate.protocol_payload().context(),
            &middleware_headers,
        );
        let processed = self.prepare_generate_request(&generate, upstream, &context);
        let native_scope = processed.checked_native_continuation_scope(&context, direct_model)?;
        let mut upstream_request = processed.upstream;
        upstream_request.client_api_key_id = Some(context.client_api_key_ref().as_str().to_owned());
        let session_transport_key =
            derive_codex_transport_key(&upstream_request, context.client_api_key_ref());
        let previous_session = processed.previous_session;
        let reviewer_model = (direct_model
            || guardian::is_reviewer(&generate)
            || previous_session
                .as_ref()
                .is_some_and(|state| state.reviewer_model.is_some()))
        .then(|| upstream_model.as_str().to_owned());
        let continuation_requested = processed.continuation_requested;
        if !context.is_diagnostic_required_account() {
            self.selector
                .validate_selected_affinity(
                    &mut lease,
                    processed.session_affinity.as_ref(),
                    processed.cyber_policy_session_key.as_ref(),
                    context.account_selection_policy(),
                )
                .await
                .map_err(map_selection_error)?;
        }
        self.remember_generate_turn(
            &generate,
            &middleware_headers,
            &context,
            processed.session_affinity.as_ref(),
        )
        .await?;
        let lease = Arc::new(lease);
        if previous_session.as_ref().is_some_and(|state| {
            state
                .credential_revision
                .is_some_and(|revision| revision != lease.account().revision().get())
        }) {
            return Err(continuation_replay_required_error("scope_unavailable"));
        }
        let provider_kind = ProviderKind::new(PROVIDER_NAME)
            .map_err(|_| provider_error(ProviderErrorKind::Protocol, UpstreamSendState::NotSent))?;
        let codex_oauth = matches!(
            lease.authentication(),
            crate::credential::CodexRuntimeAuthentication::OAuth(_)
        );
        let siwc = matches!(
            lease.authentication(),
            crate::credential::CodexRuntimeAuthentication::Siwc(_)
        );
        let oauth_identity = (codex_oauth || siwc)
            .then(|| crate::request_identity::oauth_identity_key(lease.account()));
        let native_owner = context.continuation().and_then(ContinuationBinding::pinned);
        let state_owner_cross_account = native_owner
            .is_some_and(|owner| !owner.matches(&provider_kind, lease.account_id()))
            || context
                .account_state_owner()
                .is_some_and(|owner| !owner.matches(&provider_kind, lease.account_id()))
            || previous_session.as_ref().is_some_and(|state| {
                state.account_id != lease.account_id().as_str()
                    || state
                        .oauth_identity
                        .as_ref()
                        .is_some_and(|identity| Some(identity) != oauth_identity.as_ref())
            });
        let has_explicit_state_owner = context.account_state_owner().is_some()
            || previous_session.is_some()
            || native_owner.is_some();
        let account_scope =
            if state_owner_cross_account || (!has_explicit_state_owner && lease.account_switch()) {
                RequestAccountScope::Different
            } else if has_explicit_state_owner {
                RequestAccountScope::Same
            } else {
                RequestAccountScope::Unknown
            };
        if context.continuation_attempt() != ContinuationAttempt::None
            && let Some(continuation) = context.continuation()
        {
            match continuation {
                ContinuationBinding::Pinned(continuation) => {
                    let previous_response_scope = match context.continuation_attempt() {
                        ContinuationAttempt::Native => native_scope,
                        ContinuationAttempt::ReplayOwner | ContinuationAttempt::ReplayAny => {
                            PreviousResponseScope::ExternalUnknown
                        }
                        ContinuationAttempt::None
                        | ContinuationAttempt::RotateForClientReplay(_) => {
                            PreviousResponseScope::ExternalUnknown
                        }
                    };
                    upstream_request.set_previous_response_id(Some(
                        continuation.upstream_response_id().as_str().to_owned(),
                    ));
                    upstream_request.previous_response_scope = Some(previous_response_scope);
                }
                ContinuationBinding::External(previous_response_id) => {
                    upstream_request
                        .set_previous_response_id(Some(previous_response_id.as_str().to_owned()));
                    upstream_request.previous_response_scope =
                        Some(PreviousResponseScope::ExternalUnknown);
                }
            }
        }
        if upstream_request.previous_response_id().is_some()
            && !account_scope.can_reuse_account_state()
        {
            return Err(continuation_replay_required_error("scope_unavailable"));
        }
        if upstream_request.previous_response_id().is_some()
            && upstream_request.generate()
            && previous_session.as_ref().is_some_and(|state| {
                state.continuation_scope == OpenAiContinuationScope::ReplayRequired
            })
        {
            // 上一轮已确认需要重放，只有客户端持有完整历史
            return Err(continuation_replay_required_error("scope_unavailable"));
        }
        if siwc {
            crate::transport::siwc::validate(upstream_request.body())?;
        }
        let trace = context.trace();
        let state_before = trace
            .is_enabled()
            .then(|| crate::transport::diagnostics::evidence::request_state(&upstream_request));
        let effective_guardian = upstream_request.effective_guardian_role(&middleware_headers);
        let guardian_role = effective_guardian.filter(|_| codex_oauth);
        let guardian_parent = (!state_owner_cross_account
            && matches!(
                guardian_role,
                Some(CodexGuardianRole::Reviewer | CodexGuardianRole::Classifier)
            ))
        .then(|| {
            upstream_request
                .client_metadata()?
                .get("parent_response_id")?
                .as_str()
        })
        .flatten()
        .and_then(|response_id| {
            self.guardian_routing
                .get(context.client_api_key_ref(), lease.account(), response_id)
                .map(|affinity| (response_id.to_owned(), affinity))
        });
        let client = self.client_for_request(&context, lease.account())?;
        let installation_id = client.profile_state().effective_installation_id(
            context.client_api_key_ref(),
            lease.account_id(),
            lease.installation_id(),
        );
        scope_request_to_account(
            &mut upstream_request,
            &installation_id,
            account_scope,
            effective_guardian,
        );
        // 父响应的可信关联只恢复此字段，不把首次 Guardian 请求的其他账号状态视为可信
        if guardian_role.is_some()
            && let Some(Value::Object(metadata)) =
                upstream_request.body_mut().get_mut("client_metadata")
        {
            metadata.remove("guardian_credits_requested");
            if let Some((response_id, _)) = &guardian_parent {
                metadata.insert(
                    "parent_response_id".to_owned(),
                    Value::String(response_id.clone()),
                );
            } else {
                metadata.remove("parent_response_id");
            }
        }
        if let Some(before) = state_before {
            trace.record_evidence("provider.request.account_scope", serde_json::json!({
                "scope": match account_scope {
                    RequestAccountScope::Same => "same",
                    RequestAccountScope::Different => "different",
                    RequestAccountScope::Unknown => "unknown",
                },
                "explicitStateOwner": has_explicit_state_owner,
                "ownerCrossAccount": state_owner_cross_account,
                "accountSwitch": lease.account_switch(),
                "accountStateReusable": account_scope.can_reuse_account_state(),
                "before": before,
                "after": crate::transport::diagnostics::evidence::request_state(&upstream_request),
            }));
        }
        let location = lease
            .account()
            .request_location()
            .or(context.request_location());
        if codex_oauth {
            // 对齐官方客户端未开启 Daybreak 的正式轮次；预热和显式选档保持原样
            if upstream_request.generate()
                && !upstream_request.body().contains_key("access_programs")
                && lease.advertises_standard_cyber(&upstream_model)
            {
                upstream_request.body_mut().insert(
                    "access_programs".to_owned(),
                    serde_json::json!({"cyber": "standard"}),
                );
            }
            if matches!(
                guardian_role,
                Some(CodexGuardianRole::Reviewer | CodexGuardianRole::Classifier)
            ) {
                upstream_request.body_mut().shift_remove("service_tier");
            }
            let responses_lite = upstream_request.responses_lite.as_deref() == Some("true");
            crate::compat::normalize_selected_codex_downstream_body(
                upstream_request.body_mut(),
                responses_lite,
                &middleware_headers,
                context.request_id().as_str(),
            );
            apply_codex_request_country(
                upstream_request.body_mut(),
                location,
                &context.openai_request_settings().request_country,
            );
        }
        align_structured_location_fields(upstream_request.body_mut(), location);
        // 压缩请求的传输意图可能只在 client_metadata 中，出站裁剪前读取
        let http_only = lease.transport() == crate::credential::ResponsesTransport::Http;
        let requested_transport = if http_only {
            CodexProviderTransport::HttpOnly
        } else {
            selected_transport(&upstream_request, guardian_role)
        };
        // SIWC 出站会移除配置更新，原生续接仍需保存本轮生效的覆盖值
        let reasoning_effort_override = gateway_protocol::openai::codex::reasoning_effort_override(
            upstream_request.body(),
            previous_session
                .as_ref()
                .and_then(|state| state.reasoning_effort_override.as_ref()),
        )
        .cloned();
        crate::compat::normalize_responses_options(upstream_request.body_mut(), siwc);
        if siwc {
            crate::transport::siwc::prepare(
                upstream_request.body_mut(),
                reasoning_effort_override.as_ref(),
            );
            // SIWC 不发送业务头，不能用这些头拒绝握手或拆分同一上游连接
            middleware_headers.clear();
        }
        if context.account_eligibility()
            == gateway_core::account::AccountEligibilityPolicy::FreezeRecovery
            && let Some(effort) = lease.lowest_reasoning_effort(&upstream_model)
        {
            upstream_request.body_mut().insert(
                "reasoning".to_owned(),
                serde_json::json!({"effort": effort}),
            );
        }
        let requirement = transport_requirement(&upstream_request);
        // SIWC 不持久化响应，只有连接池能证明原连接仍持有该响应
        if siwc
            && upstream_request.previous_response_id().is_some()
            && requirement != TransportRequirement::ExactWebSocketContinuation
        {
            return Err(continuation_replay_required_error("scope_unavailable"));
        }
        if http_only && requirement.requires_websocket() {
            return Err(provider_error(
                ProviderErrorKind::Unsupported,
                UpstreamSendState::NotSent,
            ));
        }
        let session_http_fallback = requirement.allows_pre_send_http_fallback()
            && session_transport_key
                .as_ref()
                .is_some_and(|key| self.session_transport_recovery.uses_http(key));
        let transport = if requirement.requires_websocket() {
            CodexProviderTransport::PreferWebSocket
        } else if context.transport() == AttemptTransport::Fallback || session_http_fallback {
            CodexProviderTransport::HttpOnly
        } else {
            requested_transport
        };
        if transport == CodexProviderTransport::PreferWebSocket
            && middleware_headers.iter().any(|header| {
                match HeaderValue::from_bytes(header.value()) {
                    Ok(value) => value.to_str().is_err(),
                    Err(_) => true,
                }
            })
        {
            return Err(provider_error(
                ProviderErrorKind::Protocol,
                UpstreamSendState::NotSent,
            ));
        }
        apply_transport(&mut upstream_request, transport);
        let outbound_middleware = context.outbound_middleware(
            provider_kind.clone(),
            Some(upstream_model.as_str().to_owned()),
            lease.account_id().clone(),
        );
        let metadata = ProviderCallMetadata::new(
            provider_kind,
            upstream_model.clone(),
            lease.account_id().clone(),
            UpstreamTransport::new(transport_name(transport)).map_err(|_| {
                provider_error(ProviderErrorKind::Protocol, UpstreamSendState::NotSent)
            })?,
        )
        .with_credential_revision(lease.account().revision())
        .with_account_snapshot(Some(
            gateway_core::account::AccountHistorySnapshot::from_account(lease.account()),
        ))
        .with_selection_observation(ProviderSelectionObservation::new(
            account_selection_wait_ms,
            lease.capacity_snapshot(),
        ));
        let response_store = upstream_request.store();
        let session_capture =
            (!continuation_requested || previous_session.is_some()).then(|| OpenAiSessionCapture {
                account_id: lease.account_id().as_str().to_owned(),
                reviewer_model,
                oauth_identity,
                credential_revision: matches!(
                    lease.authentication(),
                    crate::credential::CodexRuntimeAuthentication::ApiKey(_)
                )
                .then_some(lease.account().revision().get()),
                conversation_id: upstream_request.local_conversation_id.clone(),
                reasoning_effort_override,
                response_store,
                oversized_http: false,
                continuation_scope: None,
            });
        let allows_account_state_mutation = lease.allows_account_state_mutation();
        let session_transport_key_hash = session_transport_key
            .as_ref()
            .map(|key| key.expose_to_store().chars().take(12).collect());
        let websocket_retry_count = match context.transport() {
            AttemptTransport::Retry(retry_index) => retry_index.get(),
            AttemptTransport::Default | AttemptTransport::Fallback => 0,
        };
        let events = cold_response_stream(ColdResponse {
            installation_id,
            client: lease
                .authentication()
                .model_client_for_account(&client, lease.account())
                .map_err(|error| map_client_error(error, UpstreamSendState::NotSent, None).error)?
                .with_routing_affinity(
                    guardian_parent
                        .filter(|_| guardian_role == Some(CodexGuardianRole::Reviewer))
                        .and_then(|(_, parent)| parent.affinity),
                )
                .with_connection_budget(context.connection_budget().clone())
                .with_middleware_headers(middleware_headers)
                .with_outbound_middleware(outbound_middleware)
                .with_account_privacy(
                    context.privacy(),
                    context.cancellation().clone(),
                    lease.account(),
                    processed
                        .session_affinity
                        .as_ref()
                        .map(|affinity| affinity.persistence_hash()),
                ),
            response_origin: self.responses_url.clone(),
            request: upstream_request,
            upstream_model,
            transport_policy: transport,
            context,
            selector: Arc::clone(&self.selector),
            quota: Arc::clone(&self.quota),
            catalog: Arc::clone(&self.catalog),
            lease: Arc::clone(&lease),
            session_transport_key,
            session_transport_key_hash,
            session_transport_recovery: self.session_transport_recovery.clone(),
            guardian_routing: self.guardian_routing.clone(),
            websocket_retry_count,
            stream_max_retries: self.stream_max_retries,
            session_capture,
        });
        let stream = ProviderStream::new(metadata, events, lease);
        Ok(if allows_account_state_mutation {
            stream.with_filtered_account_feedback(
                Arc::clone(&self.account_feedback),
                openai_failure_affects_account_score,
            )
        } else {
            stream
        })
    }
}

impl CodexProvider {
    // 原生协议严格匹配已选账号，只有 Chat 进入内置转换装配
    async fn execute_selected_protocol_generate(
        self: Arc<Self>,
        operation: Operation,
        headers: Vec<MiddlewareHeader>,
        model: UpstreamModelId,
        context: AttemptContext,
        selected: SelectedGenerate,
    ) -> Result<ProviderStream, ProviderError> {
        if operation.capability_requirements() != selected.frozen_requirements {
            return Err(ProviderError::invalid_request(
                "Middleware changed generation capabilities after account selection.",
            ));
        }
        match (
            operation.protocol(),
            selected.lease.authentication().api_protocol(),
        ) {
            (gateway_protocol::chat_completions::CHAT_PROTOCOL, _) => {
                self.execute_selected_chat(operation, headers, model, context, selected)
                    .await
            }
            (OPENAI_PROTOCOL, crate::credential::ApiKeyProtocol::Responses) => {
                self.execute_selected_generate(operation, headers, model, context, selected)
                    .await
            }
            (
                gateway_protocol::anthropic::ANTHROPIC_PROTOCOL,
                crate::credential::ApiKeyProtocol::Messages,
            ) => {
                self.execute_native_messages(operation, headers, model, context, selected)
                    .await
            }
            _ => Err(provider_error(
                ProviderErrorKind::Unsupported,
                UpstreamSendState::NotSent,
            )),
        }
    }
}
