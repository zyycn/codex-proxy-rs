//! OpenAI attempt 的选择、发送与响应流执行

use crate::transport::client::{EndpointBody, EndpointResponse, JsonEndpoint, Transcription};
use crate::transport::protocol::responses::{SocketAttempt, SocketLocation};

use super::*;
use crate::credential::{CodexSelectionModel, MediaAccess, session_affinity_with_headers};
use crate::transport::{CodexTransportDecision, CorrelationScope, ModelRefreshHint, ResponseChunk};
use gateway_core::account::GroupFeature;
use gateway_core::operation::RawJsonPayload;
use gateway_core::operation::{ProviderHttpMethod, ProviderHttpRequest};

const MAX_COOKIE_HEADER_BYTES: usize = 16 * 1024;

impl CodexProvider {
    pub(super) async fn execute_selected_generate(
        self: Arc<Self>,
        operation: Operation,
        middleware_headers: Vec<MiddlewareHeader>,
        upstream_model: UpstreamModelId,
        context: AttemptContext,
        selected: SelectedGenerate,
        history_protocol: HistoryProtocol,
    ) -> Result<ProviderStream, ProviderError> {
        let SelectedGenerate {
            previous_session,
            oauth_identity,
            state_owner_relation,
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
        crate::transport::diagnostics::evidence::record_input(&context.trace(), &generate);
        let mut upstream = encode_generate_payload(&generate, upstream_model.as_str(), || {
            lease.should_replace_none_with_low(&upstream_model)
        })
        .map_err(map_request_error)?;
        upstream.history_protocol = history_protocol;
        upstream.fresh_http_history = context.history_unavailable();
        if history_protocol == HistoryProtocol::Chat {
            upstream.apply_response_exclusion_defaults();
        }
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
        let continuation_requested = generate.native_continuation_requested();
        let native_scope = checked_native_continuation_scope(
            previous_session.as_ref(),
            continuation_requested,
            upstream.model(),
            &context,
            direct_model,
        )?;
        // 本地会话与传输隔离共用一次锚点计算，已有会话和显式线程仍分别优先
        let anchor = crate::transport::request::derive_conversation_anchor(&upstream);
        if let Some(conversation_id) = previous_session
            .as_ref()
            .and_then(|state| state.conversation_id.as_ref())
        {
            upstream.local_conversation_id = Some(conversation_id.clone());
        } else if let (Some(identity), Some((_, value))) = (&self.session_identity, &anchor) {
            upstream.local_conversation_id = Some(identity.local_conversation_id(value));
        }
        let session_affinity =
            derive_codex_session_affinity(&upstream, context.client_api_key_ref());
        let cyber_policy_session_key = derive_codex_cyber_policy_session_key(
            generate.protocol_payload(),
            context.client_api_key_ref(),
        );
        let mut upstream_request = upstream;
        upstream_request.client_api_key_id = Some(context.client_api_key_ref().as_str().to_owned());
        let session_transport_key = derive_codex_transport_key(
            upstream_request.client_thread_id.as_deref(),
            anchor,
            context.client_api_key_ref(),
        );
        let reviewer_model = (direct_model
            || guardian::is_reviewer(&generate)
            || previous_session
                .as_ref()
                .is_some_and(|state| state.reviewer_model.is_some()))
        .then(|| upstream_model.as_str().to_owned());
        if !context.is_diagnostic_required_account() {
            self.selector
                .validate_selected_affinity(
                    &mut lease,
                    session_affinity.as_ref(),
                    cyber_policy_session_key.as_ref(),
                    context.account_selection_policy(),
                )
                .await
                .map_err(map_selection_error)?;
        }
        self.remember_generate_turn(
            &generate,
            &middleware_headers,
            &context,
            session_affinity.as_ref(),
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
        let state_owner_cross_account = state_owner_relation == AccountRelation::Different;
        let has_explicit_state_owner = state_owner_relation != AccountRelation::Unknown;
        // 同一会话绑定本身不证明客户端携带的原生状态可以复用
        let account_scope = match state_owner_relation {
            AccountRelation::Different => RequestAccountScope::Different,
            AccountRelation::Same => RequestAccountScope::Same,
            AccountRelation::Unknown if lease.account_switch() => RequestAccountScope::Different,
            AccountRelation::Unknown => RequestAccountScope::Unknown,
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
        let trace = context.trace();
        let state_before = trace
            .is_enabled()
            .then(|| crate::transport::diagnostics::evidence::request_state(&upstream_request));
        let codex_oauth = oauth_identity.is_some();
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
        if client.socket_pool().is_some_and(|pool| pool.clustered()) {
            upstream_request.socket_attempt = Some(Box::new(SocketAttempt {
                previous: previous_session
                    .as_ref()
                    .and_then(|state| state.socket.clone()),
                request: context.request_id().as_str().to_owned(),
                attempt: context.attempt_index().get(),
                deadline: context.deadline().at(),
            }));
        }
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
        // 出站正文定型后只解释一次历史，供传输、续接状态与请求摘要共用
        let mut semantics = upstream_request.semantics(
            previous_session
                .as_ref()
                .and_then(|state| state.reasoning_effort_override.as_deref()),
        );
        // 请求摘要只呈现预设，推理强度原文无需跨上游等待保存
        semantics.reasoning_effort = None;
        let reasoning_effort_override = semantics.reasoning_effort_override.take();
        let requirement = transport_requirement(&upstream_request);
        let http_only = lease.transport() == crate::credential::ResponsesTransport::Http;
        if http_only && requirement.requires_websocket() {
            return Err(provider_error(
                ProviderErrorKind::Unsupported,
                UpstreamSendState::NotSent,
            ));
        }
        let requested_transport = if http_only {
            CodexProviderTransport::HttpOnly
        } else {
            selected_transport(&upstream_request, guardian_role, semantics.compact)
        };
        let session_http_fallback = requested_transport == CodexProviderTransport::PreferWebSocket
            && requirement.allows_pre_send_http_fallback()
            && session_transport_key.as_ref().is_some_and(|key| {
                self.session_transport_recovery.uses_http(
                    key,
                    context.attempt_index().get() == 1
                        && context.transport() == AttemptTransport::Default,
                )
            });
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
                socket: None,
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
                    session_affinity
                        .as_ref()
                        .map(|affinity| affinity.persistence_hash()),
                ),
            response_origin: self.responses_url.clone(),
            request: upstream_request,
            semantics,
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
    pub(super) async fn execute_image(
        self: Arc<Self>,
        image: &ImageRequest,
        candidate: &ProviderCandidate,
        context: AttemptContext,
    ) -> Result<ProviderStream, ProviderError> {
        if image.payload().protocol() != OPENAI_PROTOCOL || candidate.upstream_model().is_some() {
            return Err(provider_error(
                ProviderErrorKind::InvalidRequest,
                UpstreamSendState::NotSent,
            ));
        }
        let (endpoint_path, response_origin) = match image.kind() {
            ImageRequestKind::Generation => (
                CODEX_IMAGE_GENERATIONS_PATH,
                self.image_generations_url.clone(),
            ),
            ImageRequestKind::Edit => (CODEX_IMAGE_EDITS_PATH, self.image_edits_url.clone()),
        };
        let image_turn_id = image
            .payload()
            .context()
            .get("image_turn_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let session_affinity = self
            .image_session_affinity(image.payload(), &[], &context)
            .await?;
        self.execute_raw_json_endpoint(
            context,
            RawJsonEndpointRequest {
                operation: Operation::GenerateImage(image.clone()),
                response_origin,
                target: JsonTarget::Native(endpoint_path),
                image_turn_id,
                session_affinity,
            },
        )
        .await
    }

    async fn image_session_affinity(
        &self,
        payload: &RawJsonPayload,
        headers: &[MiddlewareHeader],
        context: &AttemptContext,
    ) -> Result<Option<CodexSessionAffinity>, ProviderError> {
        if context.is_diagnostic_required_account() {
            return Ok(None);
        }
        let explicit = derive_endpoint_affinity_with_headers(
            payload,
            context.client_api_key_ref(),
            "session_id",
            headers,
        );
        let turn = headers
            .iter()
            .find(|header| header.name().eq_ignore_ascii_case("x-codex-image-turn-id"))
            .and_then(|header| std::str::from_utf8(header.value()).ok())
            .or_else(|| {
                payload
                    .context()
                    .get("image_turn_id")
                    .and_then(Value::as_str)
            });
        let inferred = if let Some(alias) =
            turn.and_then(|turn| derive_turn_alias(turn, context.client_api_key_ref()))
        {
            self.selector
                .session_for_turn(&alias)
                .await
                .map_err(map_selection_error)?
        } else {
            None
        };
        if explicit
            .as_ref()
            .zip(inferred.as_ref())
            .is_some_and(|(explicit, inferred)| explicit.key() != inferred.key())
        {
            return Err(provider_error(
                ProviderErrorKind::InvalidRequest,
                UpstreamSendState::NotSent,
            )
            .with_retry_prohibited());
        }
        let follow_only = inferred
            .as_ref()
            .is_some_and(CodexSessionAffinity::follow_only)
            || explicit
                .as_ref()
                .is_some_and(CodexSessionAffinity::follow_only);
        Ok(inferred
            .or(explicit)
            .map(|affinity| affinity.with_follow_only(follow_only)))
    }

    pub(super) async fn execute_search(
        self: Arc<Self>,
        search: &StandaloneSearchRequest,
        candidate: &ProviderCandidate,
        context: AttemptContext,
    ) -> Result<ProviderStream, ProviderError> {
        if search.payload().protocol() != OPENAI_PROTOCOL || candidate.upstream_model().is_some() {
            return Err(provider_error(
                ProviderErrorKind::InvalidRequest,
                UpstreamSendState::NotSent,
            ));
        }
        let session_affinity = derive_codex_endpoint_session_affinity(
            search.payload(),
            context.client_api_key_ref(),
            "id",
        );
        let response_origin = self.search_url.clone();
        self.execute_raw_json_endpoint(
            context,
            RawJsonEndpointRequest {
                operation: Operation::Search(search.clone()),
                response_origin,
                target: JsonTarget::Native(CODEX_ALPHA_SEARCH_PATH),
                image_turn_id: None,
                session_affinity,
            },
        )
        .await
    }

    pub(super) async fn execute_transcription(
        self: Arc<Self>,
        request: &ProviderHttpRequest,
        mut context: AttemptContext,
    ) -> Result<ProviderStream, ProviderError> {
        context.require_group_feature(GroupFeature::Transcription)?;
        let invalid = || ProviderError::invalid_request("Invalid transcription request.");
        if request.method() != ProviderHttpMethod::Post
            || request.query().is_some()
            || request.payload().protocol() != OPENAI_PROTOCOL
            || request.payload().body().is_empty()
        {
            return Err(invalid());
        }
        let upload = Transcription::from_request(request).ok_or_else(invalid)?;
        let response_origin = self
            .client
            .endpoint_origin(crate::transport::TRANSCRIBE_PATH)
            .map_err(|_| provider_error(ProviderErrorKind::Protocol, UpstreamSendState::NotSent))?;
        let session_affinity = session_affinity_with_headers(
            &Map::new(),
            request.payload().context(),
            &[],
            context.client_api_key_ref(),
        );
        self.execute_raw_json_endpoint(
            context,
            RawJsonEndpointRequest {
                operation: Operation::ProviderHttp(request.clone()),
                response_origin,
                target: JsonTarget::Transcription(upload),
                image_turn_id: None,
                session_affinity,
            },
        )
        .await
    }

    pub(super) async fn execute_media(
        self: Arc<Self>,
        request: &gateway_core::operation::ProviderHttpRequest,
        context: AttemptContext,
    ) -> Result<ProviderStream, ProviderError> {
        let media = self
            .resources
            .prepare_media(
                request,
                context.client_api_key_ref(),
                context
                    .account_scope()
                    .map(|scope| scope.permissions())
                    .unwrap_or_default(),
            )
            .await?;
        let mut context = context;
        if let Some(feature) = media.feature() {
            context.require_group_feature(feature)?;
        }
        self.discover_or_execute_media(request, context, media)
            .await
    }

    pub(super) async fn execute_media_request(
        self: Arc<Self>,
        request: &gateway_core::operation::ProviderHttpRequest,
        context: AttemptContext,
        media: media::MediaRequest,
    ) -> Result<ProviderStream, ProviderError> {
        let session_affinity = media.affinity(request, &[], context.client_api_key_ref());
        let response_origin = self
            .client
            .endpoint_origin(&media.path)
            .map_err(|_| provider_error(ProviderErrorKind::Protocol, UpstreamSendState::NotSent))?;
        self.execute_raw_json_endpoint(
            context,
            RawJsonEndpointRequest {
                operation: Operation::ProviderHttp(request.clone()),
                response_origin,
                target: JsonTarget::Media(Box::new(media)),
                image_turn_id: None,
                session_affinity,
            },
        )
        .await
    }

    async fn execute_raw_json_endpoint(
        self: Arc<Self>,
        context: AttemptContext,
        request: RawJsonEndpointRequest,
    ) -> Result<ProviderStream, ProviderError> {
        let requested_model = match &request.operation {
            Operation::GenerateImage(image) => endpoint_requested_model(image.payload()),
            Operation::Search(search) => endpoint_requested_model(search.payload()),
            _ => None,
        };
        let model = if matches!(request.target, JsonTarget::Transcription(_)) {
            // 官方听写只要求 ChatGPT 登录，无指定模型或已知付费档位限制
            CodexSelectionModel::Media(None, None, MediaAccess::OAuth)
        } else if let JsonTarget::Media(media) = &request.target {
            media.selection()
        } else if matches!(&request.operation, Operation::GenerateImage(_)) {
            CodexSelectionModel::Image(requested_model.as_ref().map(|model| model.as_str()))
        } else {
            CodexSelectionModel::Search(requested_model.as_ref().map(|model| model.as_str()))
        };
        if !context.is_diagnostic_required_account()
            && context
                .account_scope()
                .is_some_and(|scope| model.groups_deny(scope))
        {
            return Err(provider_error(
                ProviderErrorKind::RequestPolicyDenied,
                UpstreamSendState::NotSent,
            )
            .with_retry_prohibited()
            .with_client_visible_upstream_error(ClientVisibleUpstreamError::new(
                gateway_core::validation::GROUP_MODEL_DENIED_MESSAGE,
                Some(gateway_core::validation::GROUP_MODEL_DENIED_CODE.to_owned()),
                None,
            )));
        }
        let selection_started_at = Instant::now();
        let lease = self
            .selector
            .select_for_provider_endpoint(&SelectCodexProviderEndpointCredential {
                request_url: &request.response_origin,
                attempt: &context,
                session_affinity: request.session_affinity.as_ref(),
                model,
            })
            .await
            .map_err(map_selection_error)?;
        if matches!(request.target, JsonTarget::Transcription(_))
            && lease.authentication().oauth().is_none()
        {
            // 即使固定账号诊断跳过本地可用性检查，也不能向 API Key 地址发送音频
            return Err(provider_error(
                ProviderErrorKind::Unsupported,
                UpstreamSendState::NotSent,
            ));
        }
        let account_selection_wait_ms =
            u64::try_from(selection_started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        let operation = request.operation.clone();
        let provider_kind = ProviderKind::new(PROVIDER_NAME)
            .map_err(|_| provider_error(ProviderErrorKind::Protocol, UpstreamSendState::NotSent))?;
        let account_id = lease.account_id().clone();
        let provider = Arc::clone(&self);
        let relation = context
            .state_owner_relation(&provider_kind, &account_id, None)
            .or_binding(lease.account_relation());
        let context = context.with_account_relation(relation);
        let terminal_context = context.clone();
        context
            .execute_middleware(
                operation,
                provider_kind,
                model.model().map(str::to_owned),
                account_id,
                Box::new(move |operation, middleware_headers| {
                    Box::pin(async move {
                        provider
                            .execute_selected_raw_json_endpoint(
                                terminal_context,
                                operation,
                                middleware_headers,
                                request,
                                lease,
                                account_selection_wait_ms,
                            )
                            .await
                    })
                }),
            )
            .await
    }

    async fn execute_selected_raw_json_endpoint(
        self: Arc<Self>,
        context: AttemptContext,
        operation: Operation,
        middleware_headers: Vec<MiddlewareHeader>,
        mut request: RawJsonEndpointRequest,
        mut lease: CodexCredentialLease,
        account_selection_wait_ms: u64,
    ) -> Result<ProviderStream, ProviderError> {
        let (affinity, body, payload_context, model) = match &operation {
            Operation::GenerateImage(image) => {
                let Operation::GenerateImage(original) = &request.operation else {
                    return Err(provider_error(
                        ProviderErrorKind::InvalidRequest,
                        UpstreamSendState::NotSent,
                    ));
                };
                if image.kind() != original.kind() || image.payload().protocol() != OPENAI_PROTOCOL
                {
                    return Err(provider_error(
                        ProviderErrorKind::InvalidRequest,
                        UpstreamSendState::NotSent,
                    ));
                }
                request.image_turn_id = image
                    .payload()
                    .context()
                    .get("image_turn_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let model = endpoint_requested_model(image.payload());
                let selection =
                    CodexSelectionModel::Image(model.as_ref().map(|model| model.as_str()));
                // 中间件可改写正文，最终图片模型必须仍被当前租约账号允许
                // 校验先于亲和变更和发送，不能在持有租约时重新选号
                if !selection.allows_account(lease.account())
                    || (!context.is_diagnostic_required_account()
                        && !context
                            .account_scope()
                            .is_some_and(|scope| selection.allows(scope, lease.account_id())))
                {
                    return Err(provider_error(
                        ProviderErrorKind::NoEligibleAccount,
                        UpstreamSendState::NotSent,
                    )
                    .with_retry_prohibited());
                }
                let affinity = self
                    .image_session_affinity(image.payload(), &middleware_headers, &context)
                    .await?;
                (
                    affinity,
                    image.payload().body().clone(),
                    image.payload().context(),
                    model,
                )
            }
            Operation::Search(search) => {
                if !matches!(&request.operation, Operation::Search(_))
                    || search.payload().protocol() != OPENAI_PROTOCOL
                {
                    return Err(provider_error(
                        ProviderErrorKind::InvalidRequest,
                        UpstreamSendState::NotSent,
                    ));
                }
                (
                    derive_endpoint_affinity_with_headers(
                        search.payload(),
                        context.client_api_key_ref(),
                        "id",
                        &middleware_headers,
                    ),
                    search.payload().body().clone(),
                    search.payload().context(),
                    endpoint_requested_model(search.payload()),
                )
            }
            Operation::ProviderHttp(http) => {
                // 文件和工具参数决定授权范围，attempt 不得在选号后替换这些参数
                if operation != request.operation {
                    return Err(ProviderError::invalid_request(
                        "The media operation changed after account selection.",
                    ));
                }
                match &request.target {
                    JsonTarget::Media(media) => (
                        media.affinity(http, &middleware_headers, context.client_api_key_ref()),
                        media.scoped_body(correlation_scope(&context, lease.account_id()))?,
                        http.payload().context(),
                        media.model.clone(),
                    ),
                    JsonTarget::Transcription(_) => (
                        session_affinity_with_headers(
                            &Map::new(),
                            http.payload().context(),
                            &middleware_headers,
                            context.client_api_key_ref(),
                        ),
                        http.payload().body().clone(),
                        http.payload().context(),
                        None,
                    ),
                    JsonTarget::Native(_) => {
                        return Err(ProviderError::invalid_request("Invalid media operation."));
                    }
                }
            }
            _ => {
                return Err(provider_error(
                    ProviderErrorKind::InvalidRequest,
                    UpstreamSendState::NotSent,
                ));
            }
        };
        if !context.is_diagnostic_required_account() {
            self.selector
                .validate_selected_affinity(
                    &mut lease,
                    affinity.as_ref(),
                    None,
                    context.account_selection_policy(),
                )
                .await
                .map_err(map_selection_error)?;
        }
        let lease = Arc::new(lease);
        let passthrough_headers =
            crate::transport::request::decode_passthrough_headers(payload_context);
        if !context.is_diagnostic_required_account()
            && let Some(affinity) = affinity.as_ref()
            && let Some(turn) = affinity.turn_alias()
        {
            self.selector
                .remember_turn(
                    turn,
                    affinity,
                    context.account_selection_policy().session_affinity_ttl(),
                )
                .await
                .map_err(map_selection_error)?;
        }
        let allows_account_state_mutation = lease.allows_account_state_mutation();
        let provider_kind = ProviderKind::new(PROVIDER_NAME)
            .map_err(|_| provider_error(ProviderErrorKind::Protocol, UpstreamSendState::NotSent))?;
        let outbound_middleware = context.outbound_middleware(
            provider_kind.clone(),
            model.map(|model| model.as_str().to_owned()),
            lease.account_id().clone(),
        );
        let stream = matches!(
            request.target,
            JsonTarget::Native(CODEX_IMAGE_GENERATIONS_PATH)
        ) && gateway_protocol::openai::image_generation_stream(&body);
        let metadata = ProviderCallMetadata::for_provider_endpoint(
            provider_kind,
            lease.account_id().clone(),
            UpstreamTransport::new(if stream {
                HTTP_SSE_TRANSPORT
            } else {
                HTTP_JSON_TRANSPORT
            })
            .map_err(|_| provider_error(ProviderErrorKind::Protocol, UpstreamSendState::NotSent))?,
        )
        .with_credential_revision(lease.account().revision())
        .with_account_snapshot(Some(
            gateway_core::account::AccountHistorySnapshot::from_account(lease.account()),
        ))
        .with_selection_observation(ProviderSelectionObservation::new(
            account_selection_wait_ms,
            lease.capacity_snapshot(),
        ));
        // Standalone Provider 端点没有可证明的账号 owner；Images/Search metadata 必须按
        // 跨账号输入收敛到当前 lease，不能沿用下游声明的账号或 installation identity
        let client = self.client_for_request(&context, lease.account())?;
        let installation_id = client.profile_state().effective_installation_id(
            context.client_api_key_ref(),
            lease.account_id(),
            lease.installation_id(),
        );
        let turn_metadata = payload_context
            .get("turn_metadata")
            .and_then(Value::as_str)
            .and_then(|metadata| {
                crate::transport::request::scope_turn_metadata(
                    metadata,
                    &installation_id,
                    RequestAccountScope::Different,
                )
            });
        let events = cold_json_response_stream(ColdJsonResponse {
            installation_id,
            client: lease
                .authentication()
                .model_client_for_account(&client, lease.account())
                .map_err(|error| map_client_error(error, UpstreamSendState::NotSent, None).error)?
                .with_middleware_headers(middleware_headers)
                .with_outbound_middleware(outbound_middleware)
                .with_account_privacy(
                    context.privacy(),
                    context.cancellation().clone(),
                    lease.account(),
                    affinity
                        .as_ref()
                        .map(|affinity| affinity.persistence_hash()),
                ),
            response_origin: request.response_origin,
            target: request.target,
            stream,
            body,
            passthrough_headers,
            image_turn_id: request.image_turn_id,
            turn_metadata,
            context,
            selector: Arc::clone(&self.selector),
            quota: Arc::clone(&self.quota),
            lease: Arc::clone(&lease),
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

enum JsonTarget {
    Transcription(Transcription),
    Native(&'static str),
    Media(Box<media::MediaRequest>),
}

struct RawJsonEndpointRequest {
    operation: Operation,
    response_origin: Url,
    target: JsonTarget,
    image_turn_id: Option<String>,
    session_affinity: Option<CodexSessionAffinity>,
}

struct ColdResponse {
    client: CodexBackendClient,
    installation_id: String,
    response_origin: Url,
    request: CodexResponsesRequest,
    semantics: gateway_protocol::openai::CodexResponsesRequestSemantics,
    upstream_model: UpstreamModelId,
    transport_policy: CodexProviderTransport,
    context: AttemptContext,
    selector: Arc<CodexCredentialSelector>,
    quota: Arc<CodexCredentialQuotaService>,
    catalog: Arc<CodexCredentialCatalogService>,
    lease: Arc<CodexCredentialLease>,
    session_transport_key: Option<ProviderSessionAffinityKey>,
    session_transport_key_hash: Option<String>,
    session_transport_recovery: CodexSessionTransportRecovery,
    guardian_routing: guardian::GuardianRouting,
    websocket_retry_count: u32,
    stream_max_retries: u32,
    session_capture: Option<OpenAiSessionCapture>,
}

struct ColdJsonResponse {
    stream: bool,
    client: CodexBackendClient,
    installation_id: String,
    response_origin: Url,
    target: JsonTarget,
    body: Bytes,
    passthrough_headers: reqwest::header::HeaderMap,
    image_turn_id: Option<String>,
    turn_metadata: Option<String>,
    context: AttemptContext,
    selector: Arc<CodexCredentialSelector>,
    quota: Arc<CodexCredentialQuotaService>,
    lease: Arc<CodexCredentialLease>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct OpenAiSessionState {
    pub(super) account_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) reviewer_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) credential_revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) oauth_identity: Option<String>,
    pub(super) conversation_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) reasoning_effort_override: Option<String>,
    pub(super) continuation_scope: OpenAiContinuationScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    socket: Option<SocketLocation>,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum OpenAiContinuationScope {
    Persisted,
    ConnectionLocal,
    ReplayRequired,
}

struct OpenAiSessionCapture {
    account_id: String,
    reviewer_model: Option<String>,
    credential_revision: Option<u64>,
    oauth_identity: Option<String>,
    conversation_id: Option<String>,
    reasoning_effort_override: Option<String>,
    response_store: bool,
    oversized_http: bool,
    continuation_scope: Option<OpenAiContinuationScope>,
    socket: Option<SocketLocation>,
}

pub(super) fn decode_openai_session_state(request: &GenerateRequest) -> Option<OpenAiSessionState> {
    request
        .provider_session_state(PROVIDER_NAME)
        .and_then(|state| serde_json::from_value(Value::Object(state.payload().clone())).ok())
}

fn encode_openai_session_state(
    state: OpenAiSessionState,
) -> Result<ProviderSessionState, ProviderError> {
    let Value::Object(payload) = serde_json::to_value(state)
        .map_err(|_| provider_error(ProviderErrorKind::Protocol, UpstreamSendState::Sent))?
    else {
        return Err(provider_error(
            ProviderErrorKind::Protocol,
            UpstreamSendState::Sent,
        ));
    };
    ProviderSessionState::new(PROVIDER_NAME, payload)
        .map_err(|_| provider_error(ProviderErrorKind::Protocol, UpstreamSendState::Sent))
}

fn encode_openai_session_capture(
    capture: &OpenAiSessionCapture,
) -> Result<ProviderSessionState, ProviderError> {
    let Some(continuation_scope) = capture.continuation_scope else {
        return Err(provider_error(
            ProviderErrorKind::Protocol,
            UpstreamSendState::Sent,
        ));
    };
    encode_openai_session_state(OpenAiSessionState {
        account_id: capture.account_id.clone(),
        reviewer_model: capture.reviewer_model.clone(),
        credential_revision: capture.credential_revision,
        oauth_identity: capture.oauth_identity.clone(),
        conversation_id: capture.conversation_id.clone(),
        reasoning_effort_override: capture.reasoning_effort_override.clone(),
        continuation_scope,
        socket: capture.socket.clone(),
    })
}

fn attach_openai_session_update(
    events: &mut [ProviderEvent],
    capture: &mut Option<OpenAiSessionCapture>,
) {
    let Some(terminal_index) = events
        .iter()
        .position(|event| terminal_response_output(event).is_some())
    else {
        return;
    };
    let Some(capture) = capture.take() else {
        return;
    };
    let Ok(update) = encode_openai_session_capture(&capture) else {
        return;
    };
    let terminal = &mut events[terminal_index];
    if capture.oversized_http
        && capture.continuation_scope == Some(OpenAiContinuationScope::ReplayRequired)
    {
        terminal.request_websocket_reconnect();
    }
    terminal.attach_session_update(update);
}

fn terminal_response_output(event: &ProviderEvent) -> Option<&[Value]> {
    let wire = event.wire_event()?;
    if wire.protocol() != OPENAI_PROTOCOL {
        return None;
    }
    let event_type = wire
        .event_type()
        .or_else(|| wire.data().get("type").and_then(Value::as_str));
    matches!(
        event_type,
        Some("response.completed" | "response.incomplete")
    )
    .then(|| {
        wire.data()
            .pointer("/response/output")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
    })
    .flatten()
}

fn selected_transport(
    request: &CodexResponsesRequest,
    guardian_role: Option<CodexGuardianRole>,
    compact: bool,
) -> CodexProviderTransport {
    // Codex 后台压缩和专用 sampler 使用独立 HTTP 请求，可能没有显式传输标记
    // 保留客户端的 HTTP 选择，显式 WS 和物理入站连接仍沿用原合同
    let dedicated_http = !request.use_websocket
        && !request.websocket_frame
        && request.downstream_websocket_connection_id.is_none()
        && (guardian_role.is_some_and(CodexGuardianRole::uses_sampler_transport) || compact);
    if request.force_http_sse || dedicated_http {
        CodexProviderTransport::HttpOnly
    } else {
        CodexProviderTransport::PreferWebSocket
    }
}

fn apply_transport(request: &mut CodexResponsesRequest, transport: CodexProviderTransport) {
    match transport {
        CodexProviderTransport::HttpOnly => {
            request.force_http_sse = true;
            request.use_websocket = false;
        }
        CodexProviderTransport::PreferWebSocket => {
            request.force_http_sse = false;
            request.use_websocket = true;
        }
    }
}

const fn transport_name(transport: CodexProviderTransport) -> &'static str {
    match transport {
        CodexProviderTransport::HttpOnly => HTTP_SSE_TRANSPORT,
        CodexProviderTransport::PreferWebSocket => WEBSOCKET_TRANSPORT,
    }
}

const fn accepts_backend_transport(
    transport: CodexProviderTransport,
    actual: CodexBackendTransport,
) -> bool {
    match transport {
        CodexProviderTransport::HttpOnly => matches!(actual, CodexBackendTransport::HttpSse),
        CodexProviderTransport::PreferWebSocket => true,
    }
}

fn correlation_scope<'a>(
    context: &'a AttemptContext,
    account: &'a gateway_core::account::ProviderAccountId,
) -> CorrelationScope<'a> {
    use gateway_core::settings::OpenAiCorrelationScope;

    let key = context.client_api_key_ref();
    match context.openai_request_settings().correlation_scope {
        OpenAiCorrelationScope::ClientAccount => CorrelationScope::ClientAccount(key, account),
        OpenAiCorrelationScope::ClientKey => CorrelationScope::ClientKey(key),
    }
}

fn codex_request_context<'a>(
    context: &'a AttemptContext,
    account: &'a ProviderAccount,
    installation_id: &'a str,
    authorization: &'a SecretString,
    cookie_header: Option<&'a SecretString>,
    account_selection: CodexAccountSelectionTelemetry<'a>,
) -> CodexRequestContext<'a> {
    CodexRequestContext {
        correlation_scope: Some(correlation_scope(context, account.id())),
        cookie_header: cookie_header.map(ExposeSecret::expose_secret),
        account_selection,
        ..CodexRequestContext::auxiliary(
            authorization.expose_secret(),
            account.upstream_account_id(),
            context.request_id().as_str(),
            Some(installation_id),
        )
    }
}

fn build_cookie_header(
    cookies: &[RuntimeCodexCookie],
) -> Result<Option<SecretString>, ProviderError> {
    if cookies.is_empty() {
        return Ok(None);
    }
    let mut header = String::new();
    for cookie in cookies {
        let value = cookie.value.expose_secret();
        if !valid_cookie_name(&cookie.name)
            || value.is_empty()
            || value.chars().any(char::is_control)
            || value.contains(';')
        {
            return Err(provider_error(
                ProviderErrorKind::Protocol,
                UpstreamSendState::NotSent,
            ));
        }
        if !header.is_empty() {
            header.push_str("; ");
        }
        header.push_str(&cookie.name);
        header.push('=');
        header.push_str(value);
        if header.len() > MAX_COOKIE_HEADER_BYTES {
            return Err(provider_error(
                ProviderErrorKind::Protocol,
                UpstreamSendState::NotSent,
            ));
        }
    }
    Ok(Some(SecretString::from(header)))
}

fn valid_cookie_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 256
        && name.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

async fn create_response_attempt(
    client: &CodexBackendClient,
    request: &mut CodexResponsesRequest,
    request_context: CodexRequestContext<'_>,
    account_id: &str,
    deadline: gateway_core::lifecycle::Deadline,
    cancellation: &CancellationToken,
) -> Result<CodexBackendStreamingResponse, CodexHandshakeAttemptError> {
    if deadline.is_elapsed() {
        return Err(CodexHandshakeAttemptError::Timeout);
    };
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(CodexHandshakeAttemptError::Cancelled),
        _ = deadline.wait() => Err(CodexHandshakeAttemptError::Timeout),
        response = client.create_response_stream_with_pool_account(
            request,
            request_context,
            Some(account_id),
        ) => response.map_err(CodexHandshakeAttemptError::Client),
    }
}

async fn create_json_attempt(
    request: &ColdJsonResponse,
    account: &ProviderAccount,
    authorization: &SecretString,
    cookie_header: Option<&SecretString>,
    account_selection: CodexAccountSelectionTelemetry<'_>,
) -> Result<EndpointResponse, CodexHandshakeAttemptError> {
    if request.context.deadline().is_elapsed() {
        return Err(CodexHandshakeAttemptError::Timeout);
    };
    let trace = request.context.trace();
    let mut request_context = codex_request_context(
        &request.context,
        account,
        &request.installation_id,
        authorization,
        cookie_header,
        account_selection,
    )
    .with_trace(&trace);
    request_context.turn_metadata = request.turn_metadata.as_deref();
    tokio::select! {
        biased;
        _ = request.context.cancellation().cancelled() => Err(CodexHandshakeAttemptError::Cancelled),
        _ = request.context.deadline().wait() => Err(CodexHandshakeAttemptError::Timeout),
        response = async {
            let endpoint = match &request.target {
                JsonTarget::Native(path) => JsonEndpoint::Native(path),
                JsonTarget::Transcription(upload) => {
                    // 音频和听写内容不进入上游正文诊断
                    request_context.trace = None;
                    return request.client.post_transcription(
                        upload, request.body.clone(), &request.passthrough_headers, request_context,
                    ).await;
                }
                JsonTarget::Media(media) => {
                    // 上传签名、工具参数和媒体内容不进入上游正文诊断
                    request_context.trace = None;
                    media.endpoint(account)
                }
            };
            request.client.post_raw_json(
                endpoint, request.body.clone(), &request.passthrough_headers,
                request.image_turn_id.as_deref(), request.stream, request_context,
            ).await
        } => response.map_err(CodexHandshakeAttemptError::Client),
    }
}

fn cold_json_response_stream(mut request: ColdJsonResponse) -> EventStream {
    Box::pin(async_stream::try_stream! {
        let allows_account_state_mutation = request.lease.allows_account_state_mutation();
        let image_endpoint = matches!(request.target, JsonTarget::Native(CODEX_IMAGE_GENERATIONS_PATH | CODEX_IMAGE_EDITS_PATH));
        let failure_context = OpenAiFailureContext {
            lease: &request.lease,
            client: &request.client,
            selector: &request.selector,
            quota: &request.quota,
            response_origin: &request.response_origin,
            cyber_policy_scope: None,
            allows_account_state_mutation,
            image_endpoint,
            upstream_model: None,
        };
        let active_account = request.lease.account().clone();
        let cookie_header = build_cookie_header(request.lease.cookies())?;
        let authorization = request
            .lease
            .authentication()
            .authorization_header()
            .map_err(|_| {
                provider_error(
                    ProviderErrorKind::Unauthorized,
                    UpstreamSendState::NotSent,
                )
            })?;
        let account_selection = CodexAccountSelectionTelemetry::new(
            request.lease.affinity_hit(),
            request.lease.escape_reason(),
            request.lease.account_switch(),
        );
        if let JsonTarget::Media(media) = &request.target {
            let ttl = request.context.account_selection_policy().session_affinity_ttl();
            tokio::select! {
                biased;
                _ = request.context.cancellation().cancelled() => Err(provider_error(
                    ProviderErrorKind::Cancelled, UpstreamSendState::NotSent,
                )),
                _ = request.context.deadline().wait() => Err(provider_error(
                    ProviderErrorKind::Timeout, UpstreamSendState::NotSent,
                )),
                result = media.admit(&active_account, ttl) => result,
            }?;
        }
        let response = create_json_attempt(
            &request,
            &active_account,
            &authorization,
            cookie_header.as_ref(),
            account_selection,
        )
        .await;
        if let Err(CodexHandshakeAttemptError::Client(error)) = &response {
            log_client_upstream_error(
                UpstreamErrorLogContext::new(&request.context, &active_account, None),
                error,
            );
        }
        let response = match response.map_err(|error| map_handshake_attempt_error(error, &active_account)) {
            Ok(response) => response,
            Err(mut failure) => {
                if let Some(observation) = failure.observation.take() {
                    yield ProviderEvent::observation(observation);
                }
                apply_failure(&failure_context, &active_account, &failure).await;
                // 单次上传无法重新读取，生成与续写在发送结果不确定时可能已消耗额度
                if matches!(&request.target, JsonTarget::Transcription(upload) if upload.is_streaming())
                    || (matches!(&request.target, JsonTarget::Media(media) if media.prohibits_replay())
                        && failure.error.send_state() != UpstreamSendState::NotSent)
                {
                    failure.error = failure.error.with_retry_prohibited();
                }
                Err(failure.error)?;
                return;
            }
        };

        let elapsed_ms = || {
            i64::try_from(request.context.timing_started_at().elapsed().as_millis())
                .unwrap_or(i64::MAX)
        };
        let mut metrics = response.transport_metrics;
        let transport = match &response.body {
            EndpointBody::Json(_) | EndpointBody::Raw(_) => CodexBackendTransport::HttpJson,
            EndpointBody::Sse(_) => CodexBackendTransport::HttpSse,
        };
        let observation = |metrics: &CodexTransportMetrics| codex_response_observation(
            transport,
            &response.diagnostics,
            &response.response_metadata,
            metrics,
            None,
            openai_response_timings(metrics, &response.response_metadata),
        );
        if transport == CodexBackendTransport::HttpJson {
            metrics.first_event_ms = Some(elapsed_ms());
        }
        if let (JsonTarget::Media(media), EndpointBody::Json(body)) = (&mut request.target, &response.body) {
            media.observe(
                &active_account,
                request.context.client_api_key_ref(),
                request.context.account_selection_policy().session_affinity_ttl(),
                body,
            ).await?;
        }
        if let Some(snapshot) = observation(&metrics) {
            yield ProviderEvent::observation(snapshot);
        }
        if allows_account_state_mutation {
            synchronize_passive_quota_headers(
                &request.quota,
                &request.lease,
                &active_account,
                &response.rate_limit_headers,
                response.diagnostics.headers_observed_at,
                image_endpoint,
                true,
            )
            .await;
            if !response.set_cookie_headers.is_empty()
                && let Err(error) = request
                    .selector
                    .capture_response_cookies(
                        &active_account,
                        request.lease.cloudflare_cookies(),
                        response.diagnostics.response_origin.as_ref().unwrap_or(&request.response_origin),
                        &response.set_cookie_headers,
                    )
                    .await
            {
                match error {
                    CredentialSelectionError::RevisionConflict(_) => tracing::debug!(
                        account_id = %active_account.id(),
                        credential_revision = active_account.revision().get(),
                        "Skipped OpenAI response cookies after credential revision changed"
                    ),
                    error => tracing::warn!(
                        account_id = %active_account.id(),
                        error = %error,
                        "Failed to persist OpenAI provider endpoint response cookies"
                    ),
                }
            }
        }

        let response_meta =
            ResponseMeta::for_provider_endpoint(request.context.request_id().as_str());
        yield ProviderEvent::canonical(GatewayEvent::Started(response_meta.clone()));
        match response.body {
            EndpointBody::Json(body) => {
                if image_endpoint
                    && let Some((usage, cost)) = images::json_metering(&request.body, &body, request.context.pricing())
                {
                    yield ProviderEvent::canonical(GatewayEvent::Usage(usage));
                    if let Some(cost) = cost {
                        yield ProviderEvent::canonical(GatewayEvent::CalculatedCost(cost));
                    }
                }
                let wire = ProtocolWireEvent::raw_json(OPENAI_PROTOCOL, body).map_err(|_| {
                    provider_error(ProviderErrorKind::Protocol, UpstreamSendState::Sent)
                })?;
                yield ProviderEvent::wire(wire);
            }
            EndpointBody::Raw(body) => {
                let wire = ProtocolWireEvent::raw_http_body(OPENAI_PROTOCOL, body).map_err(|_| {
                    provider_error(ProviderErrorKind::Protocol, UpstreamSendState::Sent)
                })?;
                yield ProviderEvent::wire(wire);
            }
            EndpointBody::Sse(body) => {
                let mut events = images::stream(body, &request.body, &request.context);
                while let Some(event) = events.next().await {
                    let event = event?;
                    if metrics.first_event_ms.is_none() {
                        metrics.first_event_ms = Some(elapsed_ms());
                        if let Some(snapshot) = observation(&metrics) {
                            yield ProviderEvent::observation(snapshot);
                        }
                    }
                    yield event;
                }
            }
        }
        if allows_account_state_mutation {
            request.selector.record_success(&active_account, request.lease.account().revision(), request.lease.authentication()).await;
        }
        yield ProviderEvent::canonical(GatewayEvent::Completed(
            response_meta.with_finish_reason(FinishReason::Stop),
        ));
    })
}

fn cold_response_stream(response: ColdResponse) -> EventStream {
    let ColdResponse {
        client,
        installation_id,
        response_origin,
        mut request,
        semantics,
        upstream_model,
        transport_policy,
        context,
        selector,
        quota,
        catalog,
        lease,
        session_transport_key,
        session_transport_key_hash,
        session_transport_recovery,
        guardian_routing,
        websocket_retry_count,
        stream_max_retries,
        mut session_capture,
    } = response;
    Box::pin(async_stream::try_stream! {
        let cyber_policy_scope = lease.cyber_policy_scope().cloned();
        let allows_account_state_mutation = lease.allows_account_state_mutation();
        let failure_context = OpenAiFailureContext {
            lease: &lease,
            client: &client,
            image_endpoint: false,
            selector: &selector,
            quota: &quota,
            response_origin: &response_origin,
            cyber_policy_scope: cyber_policy_scope.as_ref(),
            allows_account_state_mutation,
            upstream_model: Some(&upstream_model),
        };
        let mut active_account = lease.account().clone();
        let cookie_header = build_cookie_header(lease.cookies())?;
        let authorization = lease
            .authentication()
            .authorization_header()
            .map_err(|_| {
                provider_error(
                    ProviderErrorKind::Unauthorized,
                    UpstreamSendState::NotSent,
                )
            })?;
        let request_id = context.request_id().as_str().to_owned();
        let cancellation = context.cancellation().clone();
        let account_selection = CodexAccountSelectionTelemetry::new(
            lease.affinity_hit(),
            lease.escape_reason(),
            lease.account_switch(),
        );
        let request_transport_requirement = transport_requirement(&request);
        request.defer_failed_continuation = context.continuation_backoff_enabled()
            && request_transport_requirement == TransportRequirement::ExactWebSocketContinuation;
        let trace = context.trace();
        let response = create_response_attempt(
            &client,
            &mut request,
            codex_request_context(
                &context,
                &active_account,
                &installation_id,
                &authorization,
                cookie_header.as_ref(),
                account_selection,
            ).with_trace(&trace).with_response_control(context.response_control()),
            active_account.id().as_str(),
            context.deadline(),
            &cancellation,
        )
        .await;
        let has_previous_response = request.previous_response_id().is_some();
        let websocket_failure_policy = match &response {
            Err(CodexHandshakeAttemptError::Client(error))
                if transport_policy == CodexProviderTransport::PreferWebSocket =>
            {
                websocket_client_failure_policy(error)
            }
            _ => None,
        };
        if let Err(CodexHandshakeAttemptError::Client(error)) = &response {
            log_client_upstream_error(
                UpstreamErrorLogContext::new(&context, &active_account, None),
                error,
            );
        }
        let response = response.map_err(|error| map_handshake_attempt_error(error, &active_account));
        let response = match response {
            Ok(response) => response,
            Err(mut failure) => {
                if let Some(policy) = websocket_failure_policy {
                    apply_websocket_recovery_policy(
                        &mut failure,
                        WebSocketRecoveryContext {
                            policy,
                            replay_boundary: ReplayBoundary::BeforeSemanticOutput,
                            requirement: request_transport_requirement,
                            retry_count: websocket_retry_count,
                            max_retries: stream_max_retries,
                            request_id: context.request_id().as_str(),
                            attempt_index: context.attempt_index().get(),
                            account_id: active_account.id().as_str(),
                            session_transport_key: session_transport_key.as_ref(),
                            session_transport_key_hash: session_transport_key_hash.as_deref(),
                            session_transport_recovery: &session_transport_recovery,
                        },
                    );
                }
                if let Some(observation) = failure.observation.take() {
                    yield ProviderEvent::observation(observation);
                }
                apply_failure(&failure_context, &active_account, &failure)
                .await;
                Err(continuation_recovery_error(
                    failure.error,
                    has_previous_response,
                    ReplayBoundary::BeforeSemanticOutput,
                ))?;
                return;
            }
        };
        context.connection_budget().complete();
        if !accepts_backend_transport(transport_policy, response.transport) {
            let failure = MappedProviderFailure::plain(provider_error(
                ProviderErrorKind::Protocol,
                UpstreamSendState::Sent,
            ));
            apply_failure(&failure_context, &active_account, &failure)
            .await;
            Err(failure.error)?;
            return;
        }
        if let Some(capture) = session_capture.as_mut() {
            capture.oversized_http = response.transport_metrics.decision
                == Some(CodexTransportDecision::Http2WebSocketMessageTooLarge);
            capture.continuation_scope = Some(if capture.response_store {
                OpenAiContinuationScope::Persisted
            } else if response.transport == CodexBackendTransport::WebSocket
                && response.connection_local_continuation
            {
                capture.socket = response.socket_location.clone();
                OpenAiContinuationScope::ConnectionLocal
            } else {
                OpenAiContinuationScope::ReplayRequired
            });
        }
        let mut observation_state = OpenAiResponseObservationState::from_backend_response(
            &response,
            &request,
            &semantics,
        );
        let mut decoder = CodexCanonicalDecoder::new(upstream_model.as_str())
            .with_trace(trace.clone())
            .with_pricing(context.pricing().get("openai").and_then(|models| models.get(upstream_model.as_str())).cloned())
            .with_requested_service_tier(request.service_tier())
            .with_request_tool_pricing(upstream_model.as_str(), request.tools());
        // 流内恢复只依赖续接标记，在首次交付前释放已发送的完整请求副本
        let defer_failed_continuation = request.defer_failed_continuation;
        drop(request);
        drop(semantics);
        if let Some(observation) = observation_state.observation(None) {
            yield ProviderEvent::observation(observation);
        }
        let observe_etag = |account: &ProviderAccount, hint: ModelRefreshHint<'_>| {
            let result = match hint {
                ModelRefreshHint::Catalog(tag) => catalog.observe_response_etag(account, &tag),
                ModelRefreshHint::Model(tag) => catalog.observe_model_etag(account, &upstream_model, &tag),
            };
            if let Err(error) = result {
                tracing::warn!(%error, "OpenAI model ETag observation was rejected");
            }
        };
        if let Some(hint) = response.response_metadata.model_refresh_hint(response.transport) {
            observe_etag(&active_account, hint);
        }
        if allows_account_state_mutation
            && !response.set_cookie_headers.is_empty()
        {
            match selector
                .capture_response_cookies(
                    &active_account,
                    lease.cloudflare_cookies(),
                    response.diagnostics.response_origin.as_ref().unwrap_or(&response_origin),
                    &response.set_cookie_headers,
                )
                .await
            {
                Ok(outcome) => {
                    if let Some(revision) = outcome.credential_revision
                        && let Ok(current) = selector.current_account(active_account.id()).await
                        && current.revision().get() == revision
                    {
                        active_account = current;
                    }
                }
                // 迟到响应不能覆盖已更新的凭据，版本冲突属于正常跳过而非存储故障
                Err(CredentialSelectionError::RevisionConflict(_)) => {
                    tracing::debug!(
                        request_id = %request_id,
                        account_id = %active_account.id(),
                        credential_revision = active_account.revision().get(),
                        "Skipped OpenAI response cookies after credential revision changed"
                    );
                }
                Err(error) => {
                    tracing::warn!(
                        request_id = %request_id,
                        account_id = %active_account.id(),
                        credential_revision = active_account.revision().get(),
                        error = %error,
                        "Failed to persist OpenAI response cookies"
                    );
                }
            }
        }
        let response_transport = response.transport;
        let routing_affinity = response.routing_affinity;
        let codex_oauth = matches!(lease.authentication(), crate::credential::CodexRuntimeAuthentication::OAuth(_));
        let websocket_connection_id = response.websocket_connection_id;
        let mut body = response.body;
        let mut failure_diagnostics = response.diagnostics.clone();
        if response_transport == CodexBackendTransport::WebSocket {
            // opening ID 标识连接，不可作为缺失请求级错误头时的当前请求 ID
            failure_diagnostics.request_id = None;
        }
        let failure_rate_limit_headers = response.rate_limit_headers.clone();
        let mut passive_quota_observation =
            OpenAiPassiveQuotaObservation::new(response.rate_limit_headers, response.diagnostics.headers_observed_at);
        let rate_limit_updates = response.rate_limit_updates;
        let response_metadata_updates = response.response_metadata_updates;
        let mut client_events = ClientEventDelivery::new(context.allows_replayable_prelude());
        let tail = loop {
            if context.deadline().is_elapsed() {
                if allows_account_state_mutation {
                    synchronize_passive_quota(
                        &quota,
                        &lease,
                        &active_account,
                        passive_quota_observation.rate_limits(),
                        decoder.semantic_output_seen(),
                    )
                    .await;
                }
                Err(provider_error(ProviderErrorKind::Timeout, UpstreamSendState::Sent))?;
                return;
            };
            let next = tokio::select! {
                biased;
                _ = cancellation.cancelled() => Err(MappedProviderFailure::plain(provider_error(
                    ProviderErrorKind::Cancelled,
                    UpstreamSendState::Sent,
                ))),
                _ = context.deadline().wait() => Err(MappedProviderFailure::plain(provider_error(
                    ProviderErrorKind::Timeout,
                    UpstreamSendState::Sent,
                ))),
                chunk = body.next_chunk() => match chunk {
                    Some(Ok(chunk)) => Ok(Some(chunk)),
                    Some(Err(error)) => {
                        log_client_upstream_error(
                            UpstreamErrorLogContext::new(
                                &context,
                                &active_account,
                                websocket_connection_id,
                            ),
                            &error,
                        );
                        Err(map_stream_error(error))
                    }
                    None => Ok(None),
                },
            };
            let next = match next {
                Ok(next) => next,
                Err(mut failure) => {
                    let updates = take_rate_limit_updates(rate_limit_updates.as_ref()).await;
                    let rate_limits_changed = if updates.is_empty() {
                        false
                    } else {
                        passive_quota_observation.observe(&updates);
                        let update_headers = rate_limit_update_headers(&updates);
                        observation_state.merge_rate_limit_headers(&update_headers)
                    };
                    let metadata_merge = merge_response_metadata_updates(
                        response_metadata_updates.as_ref(),
                        &mut observation_state,
                    )
                    .await;
                    let observation_event = if rate_limits_changed || metadata_merge.is_some()
                        || response_transport == CodexBackendTransport::WebSocket
                    {
                        observation_state.observation(Some(&failure.error)).map(ProviderEvent::observation)
                    } else {
                        None
                    };
                    if failure.websocket_transport_retryable
                        && response_transport == CodexBackendTransport::WebSocket
                    {
                        apply_websocket_recovery_policy(
                            &mut failure,
                            WebSocketRecoveryContext {
                                policy: WebSocketFailurePolicy::Budgeted,
                                replay_boundary: ReplayBoundary::from_semantic_output(client_events.replay_closed()),
                                requirement: request_transport_requirement,
                                retry_count: websocket_retry_count,
                                max_retries: stream_max_retries,
                                request_id: context.request_id().as_str(),
                                attempt_index: context.attempt_index().get(),
                                account_id: active_account.id().as_str(),
                                session_transport_key: session_transport_key.as_ref(),
                                session_transport_key_hash: session_transport_key_hash.as_deref(),
                                session_transport_recovery: &session_transport_recovery,
                            },
                        );
                    }
                    if let Some(event) = observation_event {
                        yield event;
                    }
                    if allows_account_state_mutation {
                        synchronize_passive_quota(
                            &quota,
                            &lease,
                            &active_account,
                            passive_quota_observation.rate_limits(),
                            decoder.semantic_output_seen(),
                        )
                        .await;
                    }
                    apply_failure(&failure_context, &active_account, &failure)
                    .await;
                    Err(continuation_recovery_error(
                        failure.error,
                        has_previous_response,
                        ReplayBoundary::from_semantic_output(client_events.replay_closed()),
                    ))?;
                    return;
                }
            };
            let chunk = match next {
                Some(ResponseChunk::HttpEnd(frames)) => break frames,
                Some(chunk) => chunk,
                None => break Vec::new(),
            };
            let updates = take_rate_limit_updates(rate_limit_updates.as_ref()).await;
            let rate_limits_changed = if updates.is_empty() {
                false
            } else {
                passive_quota_observation.observe(&updates);
                observation_state.merge_rate_limit_headers(&rate_limit_update_headers(&updates))
            };
            let first_event_changed =
                observation_state.observe_stream_chunk(chunk.bytes(), context.timing_started_at());
            if let Some(hint) = chunk.model_refresh_hint() {
                observe_etag(&active_account, hint);
            }
            let decoded = decoder.push_chunk(chunk);
            let (mut events, canonical_failure) = match decoded {
                CodexCanonicalOutcome::Events(events) => (events, None),
                CodexCanonicalOutcome::Failed(failure) => {
                    let (events, error, semantic_output_seen) = failure.into_parts();
                    (events, Some((error, semantic_output_seen)))
                }
            };
            let metadata_merge = merge_response_metadata_updates(
                response_metadata_updates.as_ref(),
                &mut observation_state,
            )
            .await;
            let metadata_changed = metadata_merge.unwrap_or(false);
            let service_tier_changed = observation_state
                .observe_upstream_service_tier(decoder.response_service_tier());
            let terminal_failure = canonical_failure.map(|(error, semantic_output_seen)| {
                log_canonical_upstream_error(
                    UpstreamErrorLogContext::new(
                        &context,
                        &active_account,
                        websocket_connection_id,
                    ),
                    response_transport,
                    &error,
                );
                let atomic_upstream_failure = matches!(&error, CodexCanonicalError::Upstream(_));
                (
                    map_canonical_error(
                        error,
                        &failure_diagnostics,
                        &failure_rate_limit_headers,
                        ReplayBoundary::from_semantic_output(
                            semantic_output_seen || client_events.replay_closed(),
                        ),
                        if response.automatic_continuation {
                            automatic_continuation_retry(&events, &context, websocket_retry_count)
                        } else {
                            None
                        },
                    ),
                    atomic_upstream_failure,
                )
            });
            let timing_signals = decoder.take_timing_signals();
            if codex_oauth {
                for fact in events.iter().flat_map(ProviderEvent::canonical_facts) {
                    if let GatewayEvent::Started(meta) = fact {
                        guardian_routing.remember(context.client_api_key_ref(), &active_account, meta.response_id(), routing_affinity.as_ref());
                    }
                }
            }
            let output_timing_changed = observation_state
                .observe_timing_signals(timing_signals, context.timing_started_at());
            let upstream_timing_changed = observation_state
                .observe_upstream_response_ms(decoder.upstream_response_ms());
            let upstream_metrics_changed = observation_state
                .observe_upstream_timing_metrics(decoder.upstream_timing_metrics());
            let timing_changed = first_event_changed
                || output_timing_changed
                || upstream_timing_changed
                || upstream_metrics_changed;
            let completed = events
                .iter()
                .flat_map(ProviderEvent::canonical_facts)
                .any(|event| matches!(event, GatewayEvent::Completed(_)));
            let terminal_changed = completed
                && observation_state.mark_completed(terminal_response_is_incomplete(&events));
            if completed && terminal_failure.is_none()
                && let Some(final_chunk) = &response.final_chunk
            {
                final_chunk.finish(&mut body);
            }
            if response_transport == CodexBackendTransport::WebSocket
                && completed && terminal_failure.is_none()
                && let Some(key) = session_transport_key.as_ref()
            {
                session_transport_recovery.websocket_succeeded(key);
            }
            if allows_account_state_mutation && (completed || terminal_failure.is_some()) {
                let started = Instant::now();
                synchronize_passive_quota(
                    &quota,
                    &lease,
                    &active_account,
                    passive_quota_observation.rate_limits(),
                    completed && terminal_failure.is_none() || decoder.semantic_output_seen(),
                )
                .await;
                trace.record("provider.quota_sync", json!({
                    "durationMs": started.elapsed().as_millis(),
                }));
            }
            if let Some((failure, _)) = terminal_failure.as_ref() {
                let started = Instant::now();
                apply_failure(&failure_context, &active_account, failure)
                .await;
                trace.record("provider.account_failure", json!({
                    "durationMs": started.elapsed().as_millis(),
                }));
            }
            attach_openai_session_update(&mut events, &mut session_capture);
            if allows_account_state_mutation && completed && terminal_failure.is_none() {
                // 完成事实交给下游前更新账号健康，绑定已经在发送前完成
                let started = Instant::now();
                selector
                    .record_success(&active_account, lease.account().revision(), lease.authentication())
                    .await;
                trace.record("provider.account_success", json!({
                    "durationMs": started.elapsed().as_millis(),
                }));
                let started = Instant::now();
                selector
                    .observe_cyber_policy_success(cyber_policy_scope.as_ref())
                    .await;
                trace.record("provider.cyber_policy_success", json!({
                    "durationMs": started.elapsed().as_millis(),
                }));
            }
            if (rate_limits_changed
                || service_tier_changed
                || timing_changed
                || metadata_changed
                || terminal_changed
                || (response_transport == CodexBackendTransport::WebSocket && terminal_failure.is_some()))
                && let Some(observation) = observation_state.observation(
                    terminal_failure.as_ref().map(|(failure, _)| &failure.error)
                )
            {
                yield ProviderEvent::observation(observation);
            }
            if let Some((mut failure, atomic_upstream_failure)) = terminal_failure {
                let failure_after_commit =
                    timing_signals.semantic_output || client_events.replay_closed();
                if failure_after_commit {
                    for event in client_events.commit(events) {
                        yield event;
                    }
                } else if atomic_upstream_failure {
                    failure.error = with_atomic_failure_events(failure.error, events, &context);
                }
                let error = continuation_recovery_error(
                    failure.error,
                    has_previous_response,
                    ReplayBoundary::from_semantic_output(failure_after_commit),
                );
                if defer_failed_continuation
                    && let Some(updates) = &response_metadata_updates
                {
                    let held = updates.lock().await.failed_continuation.take();
                    if let Some(held) = held {
                        let retry = error.continuation_recovery_disposition() == Some(ContinuationRecoveryDisposition::ClientReplayRequired)
                            && context.allows_continuation_backoff(&error);
                        if held.resolve(retry).await {
                            Err(error.with_continuation_recovery_disposition(ContinuationRecoveryDisposition::RetryExactConnection))?;
                            return;
                        }
                    }
                }
                Err(error)?;
                return;
            }
            let events = client_events.forward(events, timing_signals, completed);
            for event in events {
                yield event;
            }
            if completed {
                return;
            }
        };
        let (mut events, canonical_failure) = match decoder.decode_frames(tail) {
            CodexCanonicalOutcome::Events(events) => (events, None),
            CodexCanonicalOutcome::Failed(failure) => {
                let (events, error, semantic_output_seen) = failure.into_parts();
                (events, Some((error, semantic_output_seen)))
            }
        };
        let terminal_failure = canonical_failure.map(|(error, semantic_output_seen)| {
            log_canonical_upstream_error(
                UpstreamErrorLogContext::new(
                    &context,
                    &active_account,
                    websocket_connection_id,
                ),
                response_transport,
                &error,
            );
            let atomic_upstream_failure = matches!(&error, CodexCanonicalError::Upstream(_));
            (
                map_canonical_error(
                    error,
                    &failure_diagnostics,
                    &failure_rate_limit_headers,
                    ReplayBoundary::from_semantic_output(
                        semantic_output_seen || client_events.replay_closed(),
                    ),
                    None,
                ),
                atomic_upstream_failure,
            )
        });
        let timing_signals = decoder.take_timing_signals();
        let service_tier_changed = observation_state
            .observe_upstream_service_tier(decoder.response_service_tier());
        let output_timing_changed = observation_state
            .observe_timing_signals(timing_signals, context.timing_started_at());
        let upstream_timing_changed = observation_state
            .observe_upstream_response_ms(decoder.upstream_response_ms());
        let upstream_metrics_changed = observation_state
            .observe_upstream_timing_metrics(decoder.upstream_timing_metrics());
        let timing_changed = output_timing_changed
            || upstream_timing_changed
            || upstream_metrics_changed;
        let updates = take_rate_limit_updates(rate_limit_updates.as_ref()).await;
        let rate_limits_changed = if updates.is_empty() {
            false
        } else {
            passive_quota_observation.observe(&updates);
            observation_state.merge_rate_limit_headers(&rate_limit_update_headers(&updates))
        };
        let completed = events
            .iter()
            .flat_map(ProviderEvent::canonical_facts)
            .any(|event| matches!(event, GatewayEvent::Completed(_)));
        if allows_account_state_mutation {
            synchronize_passive_quota(
                &quota,
                &lease,
                &active_account,
                passive_quota_observation.rate_limits(),
                completed && terminal_failure.is_none() || decoder.semantic_output_seen(),
            )
            .await;
        }
        if let Some((failure, _)) = terminal_failure.as_ref() {
            apply_failure(&failure_context, &active_account, failure)
            .await;
        }
        let metadata_changed = merge_response_metadata_updates(
            response_metadata_updates.as_ref(),
            &mut observation_state,
        )
        .await
        .unwrap_or(false);
        attach_openai_session_update(&mut events, &mut session_capture);
        let terminal_changed = completed
            && observation_state.mark_completed(terminal_response_is_incomplete(&events));
        if response_transport == CodexBackendTransport::WebSocket
            && completed && terminal_failure.is_none()
            && let Some(key) = session_transport_key.as_ref()
        {
            session_transport_recovery.websocket_succeeded(key);
        }
        if allows_account_state_mutation && completed && terminal_failure.is_none() {
            // 尾部 finish() 也可能产出 completed，账号健康更新先于下游 yield
            selector
                .record_success(&active_account, lease.account().revision(), lease.authentication())
                .await;
            selector
                .observe_cyber_policy_success(cyber_policy_scope.as_ref())
                .await;
        }
        if (service_tier_changed
            || timing_changed
            || rate_limits_changed
            || metadata_changed
            || terminal_changed
            || (response_transport == CodexBackendTransport::WebSocket && terminal_failure.is_some()))
            && let Some(observation) = observation_state.observation(
                terminal_failure.as_ref().map(|(failure, _)| &failure.error)
            )
        {
            yield ProviderEvent::observation(observation);
        }
        if let Some((mut failure, atomic_upstream_failure)) = terminal_failure {
            let failure_after_commit =
                timing_signals.semantic_output || client_events.replay_closed();
            if failure_after_commit {
                for event in client_events.commit(events) {
                    yield event;
                }
            } else if atomic_upstream_failure {
                failure.error = failure
                    .error
                    .with_atomic_client_events(events);
            }
            Err(continuation_recovery_error(
                failure.error,
                has_previous_response,
                ReplayBoundary::from_semantic_output(failure_after_commit),
            ))?;
            return;
        }
        let events = client_events.forward(events, timing_signals, completed);
        for event in events {
            yield event;
        }
    })
}

async fn merge_response_metadata_updates(
    updates: Option<&CodexResponseMetadataUpdates>,
    observation_state: &mut OpenAiResponseObservationState,
) -> Option<bool> {
    let turn_state = updates?.lock().await.turn_state.take()?;
    Some(observation_state.merge_client_header("x-codex-turn-state", &turn_state))
}
