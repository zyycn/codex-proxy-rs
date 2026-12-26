//! 官方 Grok Build 会话的 `gateway-core` Provider adapter

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use futures::{StreamExt, future::BoxFuture};
use gateway_core::account::{
    AccountFeedbackStats, AccountRelation, ProviderAccount, ProviderAccountId, ProviderAccountStore,
};
use gateway_core::engine::continuation::ContinuationBinding;
use gateway_core::engine::middleware::MiddlewareHeader;
use gateway_core::engine::provider::{
    EventStream, Provider, ProviderCallMetadata, ProviderRequest, ProviderSelectionObservation,
    ProviderStream,
};
use gateway_core::engine::upstream_adapter::UpstreamAdapterSelection;
use gateway_core::engine::{AttemptContext, ContinuationAttempt};
use gateway_core::error::{
    ClientVisibleUpstreamError, ContinuationFailure, ContinuationRecoveryDisposition,
    ProviderError, ProviderErrorKind,
};
use gateway_core::event::{
    GatewayEvent, ProviderEvent, ProviderResponseMetadata, ProviderResponseObservation,
    ProviderResponseTimings,
};
use gateway_core::operation::{
    CapabilityRequirements, Feature, GenerateRequest, Operation, OperationKind,
    ProviderSessionState,
};
use gateway_core::routing::{
    ModelCapabilities, ModelPresentation, ProviderCandidate, ProviderCatalogGeneration,
    ProviderKind, ProviderModelCapabilities, SupportLevel, UpstreamModelId,
};
use gateway_core::task::{
    ScheduledTask, WorkerContribution, WorkerCycleContext, WorkerDefinitionError, WorkerId,
    WorkerKind, WorkerLeaseRequest, WorkerRegistration, WorkerRunnable, WorkerSchedule,
    WorkerTaskError,
};
use gateway_core::upstream::{UpstreamSendState, UpstreamTransport};
use gateway_protocol::openai::OPENAI_PROTOCOL;
use serde_json::{Map, Value};
use url::Url;

use crate::XaiWireProfileState;
use crate::credential::{
    GrokCredentialCatalogError, GrokCredentialCatalogService, GrokCredentialQuotaService,
    GrokCredentialRecovery, GrokCredentialRecoveryOutcome, GrokCredentialRefreshOutcome,
    GrokCredentialRefreshService, GrokQuotaError,
};
use crate::profile::{GROK_CLI_RELEASE_POLL_INTERVAL, GrokCliReleaseService};
use crate::transport::config::XAI_PROVIDER_NAME;
use crate::transport::headers::{GrokClientIdentity, build_grok_headers};
use crate::transport::response::GrokResponseDecoder;
use crate::transport::{
    GROK_RESPONSES_URL, GrokCredentialFailure, GrokInferenceRequest, GrokInferenceResponse,
    GrokInferenceTransport, GrokInferenceTransportError, GrokInferenceTransportErrorKind,
    GrokInferenceTransportMetrics, GrokProviderConfigError, GrokQuotaFailureKind,
    GrokRequestEncodeError, GrokResponsesRequest, GrokSessionAffinityKey, GrokSessionSelection,
    GrokSessionSelector, GrokSessionSelectorError, SelectedGrokSession,
    classify_grok_quota_failure,
};
use crate::{GrokCatalogCapabilityEvidence, GrokCatalogModel};

mod chat;
mod continuation;
mod failure;
mod outbound;
mod stream;
mod upstream_adapter;
pub(crate) mod workers;

use continuation::*;
use failure::*;
use stream::*;

const HTTP_SSE_TRANSPORT: &str = "http_sse";
const REASONING_DECODE_FAILED_CODE: &str = "reasoning_decode_failed";
const RESPONSE_NOT_FOUND_CODES: [&str; 2] = ["not-found", "not_found"];

/// 官方 Grok Build Provider；会话选择与 HTTP SSE transport 均由外部注入
///
/// 每次调用只选择一个 OAuth 会话
/// 凭据轮换、
/// endpoint fallback 以及公开 xAI API key 推理都不在该 adapter 内
#[derive(Clone)]
pub struct GrokBuildProvider {
    selector: Arc<dyn GrokSessionSelector>,
    transport: Arc<dyn GrokInferenceTransport>,
    catalog: Arc<GrokCredentialCatalogService>,
    credential_recovery: Arc<dyn GrokCredentialRecovery>,
    account_feedback: Arc<AccountFeedbackStats>,
    client_identity: GrokClientIdentity,
    wire_profile: XaiWireProfileState,
    responses_url: Url,
}

struct PreparedGrokAttempt {
    generate: GenerateRequest,
    middleware_headers: Vec<MiddlewareHeader>,
    previous_session: Option<XaiSessionState>,
    upstream_model: UpstreamModelId,
    selected: SelectedGrokSession,
    account_selection_wait_ms: u64,
    context: AttemptContext,
}

struct SelectedGrokAttempt {
    previous_session: Result<Option<XaiSessionState>, ProviderError>,
    upstream_model: UpstreamModelId,
    selected: SelectedGrokSession,
    account_selection_wait_ms: u64,
    context: AttemptContext,
    frozen_requirements: CapabilityRequirements,
}

impl GrokBuildProvider {
    /// 在显式的会话与 transport 边界上创建 Provider
    pub fn new(
        selector: Arc<dyn GrokSessionSelector>,
        transport: Arc<dyn GrokInferenceTransport>,
        catalog: Arc<GrokCredentialCatalogService>,
        credential_recovery: Arc<dyn GrokCredentialRecovery>,
        account_feedback: Arc<AccountFeedbackStats>,
        wire_profile: XaiWireProfileState,
    ) -> Result<Self, GrokProviderConfigError> {
        let responses_url = Url::parse(GROK_RESPONSES_URL)
            .map_err(|_| GrokProviderConfigError::InvalidResponsesUrl)?;
        Ok(Self {
            selector,
            transport,
            catalog,
            credential_recovery,
            account_feedback,
            client_identity: GrokClientIdentity::new(),
            wire_profile,
            responses_url,
        })
    }
}

#[async_trait]
impl Provider for GrokBuildProvider {
    fn is_direct_account(&self, authentication_kind: &str) -> bool {
        crate::credential::is_direct_account_kind(authentication_kind)
    }

    fn resolve_request_profile(
        &self,
        configuration: &gateway_core::account::OpaqueProviderData,
    ) -> Result<gateway_core::account::OpaqueProviderData, ProviderError> {
        use crate::profile::selection::{RequestProfileSelection, object};
        let profile = RequestProfileSelection::parse(configuration)
            .and_then(|selection| selection.resolve(&self.wire_profile))
            .and_then(|profile| object(&profile))
            .map_err(|_| {
                provider_error(
                    ProviderErrorKind::InvalidRequest,
                    UpstreamSendState::NotSent,
                )
            })?;
        Ok(profile)
    }

    fn name(&self) -> &'static str {
        XAI_PROVIDER_NAME
    }

    fn catalog_generation(&self) -> ProviderCatalogGeneration {
        self.catalog.catalog_generation()
    }

    async fn query_model_capabilities(
        &self,
    ) -> Result<Vec<ProviderModelCapabilities>, ProviderError> {
        let models = self.catalog.query_models().await.map_err(|_| {
            provider_error(ProviderErrorKind::Unavailable, UpstreamSendState::NotSent)
        })?;
        Ok(models
            .into_iter()
            .map(|(model, accounts)| {
                compile_grok_model_capabilities(model).with_catalog_accounts(accounts)
            })
            .collect())
    }

    async fn execute(
        self: Arc<Self>,
        request: ProviderRequest,
        context: AttemptContext,
    ) -> Result<ProviderStream, ProviderError> {
        let candidate = request.candidate();
        if candidate.provider().as_str() != XAI_PROVIDER_NAME {
            return Err(provider_error(
                ProviderErrorKind::InvalidRequest,
                UpstreamSendState::NotSent,
            ));
        }
        preflight_context(&context)?;

        match request.operation() {
            Operation::Generate(generate) => {
                self.execute_generate(generate, candidate, context).await
            }
            _ => Err(provider_error(
                ProviderErrorKind::Unsupported,
                UpstreamSendState::NotSent,
            )),
        }
    }
}

impl GrokBuildProvider {
    fn request_wire_profile(
        &self,
        context: &AttemptContext,
    ) -> Result<XaiWireProfileState, ProviderError> {
        let profile = match context.request_profile() {
            Some(profile) => serde_json::from_value(serde_json::Value::Object(
                profile.expose_to_provider().clone(),
            ))
            .map_err(|_| {
                provider_error(
                    ProviderErrorKind::InvalidRequest,
                    UpstreamSendState::NotSent,
                )
            })?,
            None => self.wire_profile.snapshot(),
        };
        Ok(XaiWireProfileState::new(profile))
    }

    async fn execute_generate(
        self: Arc<Self>,
        generate: &GenerateRequest,
        candidate: &ProviderCandidate,
        context: AttemptContext,
    ) -> Result<ProviderStream, ProviderError> {
        let adapter =
            context.upstream_adapter(candidate.provider(), candidate_upstream_model(candidate)?)?;
        if !matches!(adapter, UpstreamAdapterSelection::Adapter(_))
            && generate
                .provider_session_state(XAI_PROVIDER_NAME)
                .is_some_and(|state| state.extension_owner().is_some())
        {
            return Err(invalid_continuation());
        }
        let selected = self
            .select_grok_attempt(generate, candidate, context, adapter)
            .await?;
        let provider_kind =
            ProviderKind::new(XAI_PROVIDER_NAME).map_err(|_| protocol_not_sent())?;
        let account_id = selected.selected.account_id().clone();
        let adapter = selected.context.upstream_adapter_for_account(
            candidate.provider(),
            &selected.upstream_model,
            &account_id,
        )?;
        let model = selected.upstream_model.as_str().to_owned();
        let middleware_context = selected.context.clone();
        let provider = Arc::clone(&self);
        middleware_context
            .execute_middleware(
                Operation::Generate(generate.clone()),
                provider_kind,
                Some(model),
                account_id,
                Box::new(move |operation, middleware_headers| {
                    Box::pin(async move {
                        if let Some(adapter) = adapter {
                            return provider.execute_upstream_adapter(
                                operation,
                                middleware_headers,
                                selected,
                                adapter,
                            );
                        }
                        provider
                            .execute_selected_grok(operation, middleware_headers, selected)
                            .await
                    })
                }),
            )
            .await
    }

    async fn select_grok_attempt(
        &self,
        generate: &GenerateRequest,
        candidate: &ProviderCandidate,
        context: AttemptContext,
        adapter: UpstreamAdapterSelection,
    ) -> Result<SelectedGrokAttempt, ProviderError> {
        let upstream_model = candidate_upstream_model(candidate)?;
        let (facts, native_error) = match grok_selection_facts(
            generate,
            upstream_model,
            &context,
            matches!(adapter, UpstreamAdapterSelection::Adapter(_)),
        ) {
            Ok(facts) => (facts, None),
            Err(error) if matches!(adapter, UpstreamAdapterSelection::PendingAccount) => {
                // 原生编码失败只排除原生候选，插件仍拥有自身协议；Core 的账号 owner 继续生效
                (
                    grok_selection_facts(generate, upstream_model, &context, true)?,
                    Some(error),
                )
            }
            Err(error) => return Err(error),
        };
        let selection_started_at = Instant::now();
        let explicit_affinity = facts
            .affinity
            .as_ref()
            .is_some_and(GrokSessionAffinityKey::is_explicit);
        let selected = select_grok_session(
            self.selector.as_ref(),
            candidate,
            &facts.model,
            &context,
            facts.account,
            facts.affinity,
            native_error.is_some(),
        )
        .await
        .map_err(|error| {
            if error.kind() == ProviderErrorKind::NoEligibleAccount {
                native_error.unwrap_or(error)
            } else {
                error
            }
        })?;
        let account_selection_wait_ms =
            u64::try_from(selection_started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        // 适配器的私有会话由插件解释，解码失败仍在原生终端报告
        let previous_session = if generate
            .provider_session_state(XAI_PROVIDER_NAME)
            .is_some_and(|state| state.extension_owner().is_some())
        {
            Ok(None)
        } else {
            decode_xai_session_state(generate)
        };
        let relation = context.state_owner_relation(
            candidate.provider(),
            selected.account_id(),
            previous_session
                .as_ref()
                .ok()
                .and_then(Option::as_ref)
                .map(|previous| previous.account_id == selected.account_id().as_str()),
        );
        // 由开场内容派生的亲和只用于缓存选号
        let context = context.with_account_relation(if explicit_affinity {
            relation.or_binding(selected.affinity_relation)
        } else {
            relation
        });
        Ok(SelectedGrokAttempt {
            previous_session,
            upstream_model: upstream_model.clone(),
            selected,
            account_selection_wait_ms,
            context,
            frozen_requirements: Operation::Generate(generate.clone()).capability_requirements(),
        })
    }

    async fn execute_selected_grok(
        &self,
        operation: Operation,
        middleware_headers: Vec<MiddlewareHeader>,
        selected: SelectedGrokAttempt,
    ) -> Result<ProviderStream, ProviderError> {
        if operation.protocol() == gateway_protocol::chat_completions::CHAT_PROTOCOL {
            if operation.capability_requirements() != selected.frozen_requirements {
                return Err(provider_error(
                    ProviderErrorKind::InvalidRequest,
                    UpstreamSendState::NotSent,
                ));
            }
            let Operation::Generate(generate) = operation else {
                return Err(protocol_not_sent());
            };
            return self.execute_selected_chat(generate, middleware_headers, selected);
        }
        let SelectedGrokAttempt {
            previous_session,
            upstream_model,
            selected,
            account_selection_wait_ms,
            context,
            frozen_requirements,
        } = selected;
        let Operation::Generate(generate) = operation else {
            return Err(protocol_not_sent());
        };
        if generate.protocol_payload().protocol() != OPENAI_PROTOCOL
            || native_request_requirements(&generate) != frozen_requirements
        {
            return Err(provider_error(
                ProviderErrorKind::InvalidRequest,
                UpstreamSendState::NotSent,
            ));
        }
        let previous_session = previous_session?;
        let operation_account = continuation_account(&context)?;
        let operation_account = merge_frozen_account_owner(&context, operation_account)?;
        validate_selected_grok_account(&selected, &context, operation_account.as_ref())?;
        let prepared = PreparedGrokAttempt {
            generate,
            middleware_headers,
            previous_session,
            upstream_model,
            selected,
            account_selection_wait_ms,
            context,
        };
        self.execute_prepared_generate(prepared).await
    }

    async fn execute_prepared_generate(
        &self,
        prepared: PreparedGrokAttempt,
    ) -> Result<ProviderStream, ProviderError> {
        let PreparedGrokAttempt {
            generate,
            middleware_headers,
            previous_session,
            upstream_model,
            selected,
            account_selection_wait_ms,
            context,
        } = prepared;
        if selected.is_api_key()
            && context.continuation().is_some()
            && previous_session.as_ref().is_some_and(|previous| {
                previous.credential_revision != Some(selected.credential_revision().get())
            })
        {
            return Err(invalid_continuation());
        }
        let mut upstream_request = GrokResponsesRequest::encode(
            &generate,
            upstream_model.as_str(),
            context.client_api_key_ref(),
        )
        .map_err(map_request_error)?;
        let wire_upstream_model = UpstreamModelId::new(
            upstream_request
                .upstream_model()
                .ok_or_else(protocol_not_sent)?
                .to_owned(),
        )
        .map_err(|_| protocol_not_sent())?;
        if context.continuation().is_some()
            && let Some(previous) = previous_session.as_ref()
        {
            upstream_request.inherit_session(previous.session_id.as_deref());
        }
        apply_continuation(&mut upstream_request, &context, selected.account_id())?;
        let session_state = Some(encode_xai_session_state(XaiSessionState {
            account_id: selected.account_id().as_str().to_owned(),
            session_id: upstream_request.session_id().map(str::to_owned),
            credential_revision: selected
                .is_api_key()
                .then_some(selected.credential_revision().get()),
        })?);
        let account_switch = account_switched(&context, &selected)
            || previous_session
                .as_ref()
                .is_some_and(|previous| previous.account_id != selected.account_id().as_str());
        let selected = Arc::new(selected);
        let allows_account_state_mutation = selected.allows_account_state_mutation();
        let metadata =
            provider_call_metadata(&upstream_model, &selected, account_selection_wait_ms)?;
        let events = cold_http_sse_stream(
            Arc::clone(&self.selector),
            Arc::clone(&self.transport),
            GrokStreamAttempt {
                client_identity: self.client_identity.clone(),
                wire_profile: self.request_wire_profile(&context)?,
                credential_recovery: Arc::clone(&self.credential_recovery),
                responses_url: self.responses_url.clone(),
                request: upstream_request,
                request_headers: crate::transport::headers::request_headers(&generate),
                account_switch,
                middleware_headers,
                upstream_model: wire_upstream_model,
                context,
                session: Arc::clone(&selected),
                session_state,
            },
        );
        let stream = ProviderStream::new(metadata, events, selected);
        let stream = if allows_account_state_mutation {
            stream.with_account_feedback(Arc::clone(&self.account_feedback))
        } else {
            stream
        };
        Ok(stream)
    }
}

fn native_request_requirements(request: &GenerateRequest) -> CapabilityRequirements {
    // 这里只读取本 Provider 已知的 Responses 能力事实
    Operation::Generate(GenerateRequest::from_protocol_payload(
        request.protocol_payload().clone(),
    ))
    .capability_requirements()
}

fn account_switched(context: &AttemptContext, selected: &SelectedGrokSession) -> bool {
    selected.affinity_relation == AccountRelation::Different
        || context.account_state_owner().is_some_and(|owner| {
            owner.provider().as_str() != XAI_PROVIDER_NAME
                || owner.account() != selected.account_id()
        })
}

struct GrokSelectionFacts {
    model: UpstreamModelId,
    account: Option<ProviderAccountId>,
    affinity: Option<GrokSessionAffinityKey>,
}

fn grok_selection_facts(
    generate: &GenerateRequest,
    upstream_model: &UpstreamModelId,
    context: &AttemptContext,
    adapted: bool,
) -> Result<GrokSelectionFacts, ProviderError> {
    let native_source = !adapted && generate.protocol_payload().protocol() == OPENAI_PROTOCOL;
    let (selection_model, operation_account, affinity) = if native_source {
        let operation_account = continuation_account(context)?;
        let request = GrokResponsesRequest::encode(
            generate,
            upstream_model.as_str(),
            context.client_api_key_ref(),
        )
        .map_err(map_request_error)?;
        let selection_model = request
            .upstream_model()
            .ok_or_else(protocol_not_sent)?
            .to_owned();
        (
            selection_model,
            merge_frozen_account_owner(context, operation_account)?,
            request.affinity().cloned(),
        )
    } else {
        // 源协议由转换插件拥有；这里只使用冻结的候选模型与 Core 账号 owner，
        // 不把未知 JSON 中的同名字段解释为 xAI 会话或亲和事实
        let operation_account = continuation_account(context)?;
        (
            upstream_model.as_str().to_owned(),
            merge_frozen_account_owner(context, operation_account)?,
            None,
        )
    };
    Ok(GrokSelectionFacts {
        model: UpstreamModelId::new(selection_model).map_err(|_| protocol_not_sent())?,
        account: operation_account,
        affinity,
    })
}

async fn select_grok_session(
    selector: &dyn GrokSessionSelector,
    candidate: &ProviderCandidate,
    wire_upstream_model: &UpstreamModelId,
    context: &AttemptContext,
    operation_account: Option<ProviderAccountId>,
    affinity: Option<GrokSessionAffinityKey>,
    adapter_required: bool,
) -> Result<SelectedGrokSession, ProviderError> {
    let required_account = context
        .required_account()
        .cloned()
        .or_else(|| operation_account.clone());
    let mut selection = GrokSessionSelection::new(
        wire_upstream_model.clone(),
        context.excluded_accounts().clone(),
        required_account.clone(),
        context.account_selection_policy(),
        context.deadline(),
        Arc::clone(candidate.account_scope()),
        context.client_api_key_ref().clone(),
    )
    .with_lease_metadata(context.lease_metadata())
    .with_cancellation(context.cancellation().clone())
    .with_concurrency_wait_budget(context.concurrency_wait_budget().clone())
    .with_request_policy(
        context.request_policy_context().cloned(),
        context.attempt_index(),
    )
    .with_eligibility_policy(context.account_eligibility())
    .with_affinity(affinity);
    selection.continuation_owner = operation_account;
    selection.upstream_context = Some(context.clone());
    selection.adapter_required = adapter_required;
    if context.deadline().is_elapsed() {
        return Err(provider_error(
            ProviderErrorKind::Timeout,
            UpstreamSendState::NotSent,
        ));
    }
    let cancellation = context.cancellation().clone();
    let selected = tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(provider_error(
            ProviderErrorKind::Cancelled,
            UpstreamSendState::NotSent,
        )),
        _ = context.deadline().wait() => Err(provider_error(
            ProviderErrorKind::Timeout,
            UpstreamSendState::NotSent,
        )),
        selected = selector.select(selection) => selected.map_err(map_selection_error),
    }?;
    if context.excluded_accounts().contains(selected.account_id())
        || required_account
            .as_ref()
            .is_some_and(|required| required != selected.account_id())
    {
        return Err(provider_error(
            ProviderErrorKind::Protocol,
            UpstreamSendState::NotSent,
        ));
    }
    Ok(selected)
}

fn provider_call_metadata(
    upstream_model: &UpstreamModelId,
    selected: &SelectedGrokSession,
    account_selection_wait_ms: u64,
) -> Result<ProviderCallMetadata, ProviderError> {
    Ok(ProviderCallMetadata::new(
        ProviderKind::new(XAI_PROVIDER_NAME).map_err(|_| protocol_not_sent())?,
        upstream_model.clone(),
        selected.account_id().clone(),
        UpstreamTransport::new(HTTP_SSE_TRANSPORT).map_err(|_| protocol_not_sent())?,
    )
    .with_credential_revision(selected.credential_revision())
    .with_account_snapshot(selected.account_snapshot().cloned())
    .with_selection_observation(ProviderSelectionObservation::new(
        account_selection_wait_ms,
        selected.capacity_snapshot(),
    )))
}

fn merge_frozen_account_owner(
    context: &AttemptContext,
    operation_account: Option<ProviderAccountId>,
) -> Result<Option<ProviderAccountId>, ProviderError> {
    if context.continuation_attempt() == ContinuationAttempt::ReplayAny {
        return Ok(operation_account);
    }
    let provider = ProviderKind::new(XAI_PROVIDER_NAME).map_err(|_| protocol_not_sent())?;
    let Some(owner) = context
        .account_state_owner()
        .filter(|owner| owner.provider() == &provider)
    else {
        return Ok(operation_account);
    };
    if operation_account
        .as_ref()
        .is_some_and(|account| account != owner.account())
    {
        return Err(invalid_continuation());
    }
    Ok(Some(owner.account().clone()))
}

fn validate_selected_grok_account(
    selected: &SelectedGrokSession,
    context: &AttemptContext,
    operation_account: Option<&ProviderAccountId>,
) -> Result<(), ProviderError> {
    if context.excluded_accounts().contains(selected.account_id())
        || context
            .required_account()
            .is_some_and(|required| required != selected.account_id())
        || operation_account.is_some_and(|required| required != selected.account_id())
    {
        return Err(protocol_not_sent());
    }
    Ok(())
}

fn candidate_upstream_model(
    candidate: &ProviderCandidate,
) -> Result<&UpstreamModelId, ProviderError> {
    candidate.upstream_model().ok_or_else(protocol_not_sent)
}

fn support(evidence: GrokCatalogCapabilityEvidence) -> SupportLevel {
    match evidence {
        GrokCatalogCapabilityEvidence::DeclaredNative => SupportLevel::Native,
        GrokCatalogCapabilityEvidence::DeclaredUnsupported => SupportLevel::Unsupported,
        GrokCatalogCapabilityEvidence::Unknown => SupportLevel::Unknown,
    }
}

fn tool_support(evidence: GrokCatalogCapabilityEvidence) -> SupportLevel {
    match evidence {
        GrokCatalogCapabilityEvidence::DeclaredNative => SupportLevel::Native,
        GrokCatalogCapabilityEvidence::DeclaredUnsupported => SupportLevel::Unsupported,
        // catalog 省略该可选字段时，Grok Build 的 Responses 工具协议仍可用；
        // Chat 由直接适配器装配工具，原生工具声明交给上游校验
        GrokCatalogCapabilityEvidence::Unknown => SupportLevel::Emulated,
    }
}

fn compile_grok_model_capabilities(model: GrokCatalogModel) -> ProviderModelCapabilities {
    let mut operations = BTreeSet::new();
    if model.capabilities().responses_api() == GrokCatalogCapabilityEvidence::DeclaredNative {
        operations.insert(OperationKind::Generate);
    }
    let capabilities = ModelCapabilities::new(
        operations,
        model
            .limits()
            .max_output_tokens()
            .map(std::num::NonZeroU64::get),
    )
    .with_native_generation_protocols([gateway_protocol::openai::OPENAI_PROTOCOL])
    .with_translated_generation_protocols([gateway_protocol::chat_completions::CHAT_PROTOCOL])
    .with_upstream_feature_validation()
    .with_feature(
        Feature::Reasoning,
        support(model.capabilities().reasoning_effort()),
    )
    .with_feature(
        Feature::Tools,
        tool_support(model.capabilities().streaming_tool_calls()),
    )
    .with_feature(Feature::Vision, SupportLevel::Unknown)
    .with_feature(Feature::JsonSchema, SupportLevel::Unknown)
    .with_feature(Feature::NativeContinuation, SupportLevel::Native);
    ProviderModelCapabilities::new(model.request_model().clone(), capabilities)
        .with_presentation(grok_model_presentation(&model))
}

fn grok_model_presentation(model: &GrokCatalogModel) -> ModelPresentation {
    let reasoning_efforts = model
        .capabilities()
        .reasoning_efforts()
        .iter()
        .map(|effort| effort.as_str().to_owned())
        .collect::<Vec<_>>();
    let reasoning_summary = reasoning_efforts.iter().any(|effort| effort != "none");
    let default_reasoning = model
        .capabilities()
        .default_reasoning_effort()
        .map(|effort| effort.as_str().to_owned());
    let context_window_tokens = model
        .limits()
        .context_window_tokens()
        .map(std::num::NonZeroU64::get);
    let tool_evidence = model.capabilities().streaming_tool_calls();

    ModelPresentation::new(
        model.display_name().map(str::to_owned),
        model.metadata().description().map(str::to_owned),
    )
    .with_reasoning(default_reasoning, reasoning_efforts)
    .with_reasoning_summary(reasoning_summary)
    .with_context_window_tokens(context_window_tokens)
    .with_max_context_window_tokens(
        model
            .limits()
            .max_context_window_tokens()
            .map(std::num::NonZeroU64::get),
    )
    .with_agent_tools(
        tool_evidence != GrokCatalogCapabilityEvidence::DeclaredUnsupported,
        tool_evidence == GrokCatalogCapabilityEvidence::DeclaredNative,
    )
    .with_search_tool(
        model.capabilities().backend_search() == GrokCatalogCapabilityEvidence::DeclaredNative,
    )
    .with_hidden(model.metadata().hidden().unwrap_or(false))
}
