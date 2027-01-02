//! 冻结账号事实后返回惰性出站流，等待 Core 完成范围检查再发送

use super::{AntigravityProvider, candidates::Target};
use crate::transport::{UpstreamResponse, unsent};
use futures::StreamExt;
use gateway_core::{
    account::{AccountEligibilityPolicy, AccountRelation},
    engine::{
        AttemptContext,
        provider::{
            ProviderCallMetadata, ProviderRequest, ProviderSelectionObservation, ProviderStream,
        },
        scheduling::Admitted,
    },
    error::{ProviderError, ProviderErrorKind as Kind},
    event::{FinishReason, GatewayEvent},
    operation::Operation,
    routing::UpstreamModelId,
    upstream::{UpstreamSendState, UpstreamTransport},
};
use gateway_protocol::{chat_completions::CHAT_PROTOCOL, genai::GENAI_PROTOCOL};
use std::{sync::Arc, time::Instant};

enum Resource {
    OAuth(crate::transport::OAuthClient),
    GenAi(crate::transport::GenAiClient),
}

impl AntigravityProvider {
    pub(super) async fn execute_native(
        self: Arc<Self>,
        request: ProviderRequest,
        ctx: AttemptContext,
    ) -> Result<ProviderStream, ProviderError> {
        match request.operation() {
            Operation::Generate(_)
                if matches!(
                    request.operation().protocol(),
                    GENAI_PROTOCOL | CHAT_PROTOCOL
                ) => {}
            Operation::CountTokens(count)
                if matches!(count.payload().protocol(), GENAI_PROTOCOL | "token-count") => {}
            _ => return Err(unsent(Kind::Unsupported)),
        }
        let model = request
            .candidate()
            .upstream_model()
            .cloned()
            .ok_or_else(|| unsent(Kind::InvalidRequest))?;
        let target = if request.candidate().uses_dedicated_web_search() {
            Target::Search
        } else {
            Target::Model
        };
        self.execute_model(request.operation(), model, ctx, target)
            .await
    }

    pub(super) async fn execute_model(
        self: Arc<Self>,
        operation: &Operation,
        model: UpstreamModelId,
        ctx: AttemptContext,
        target: Target<'_>,
    ) -> Result<ProviderStream, ProviderError> {
        let started = Instant::now();
        let affinity = super::affinity::session_key(operation, ctx.client_api_key_ref(), &model);
        let search = matches!(target, Target::Search);
        let method = if matches!(operation, Operation::CountTokens(_)) {
            "countTokens"
        } else {
            "generateContent"
        };
        let Admitted {
            value: selected,
            guard,
            ..
        } = self
            .select_account(&model, &ctx, affinity.as_ref(), target, method)
            .await?;
        let selection = ProviderSelectionObservation::new(
            u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            selected.capacity,
        );
        let native_api = matches!(
            selected.material,
            crate::credential::Authentication::ApiKey(_)
        );
        let profile = ctx
            .request_profile()
            .map(crate::profile::ClientProfile::from_frozen)
            .transpose()
            .map_err(|e| unsent(Kind::ProviderInfrastructureUnavailable).with_source(e))?
            .unwrap_or_else(|| crate::profile::default_profile(&self.release));
        let metadata = ProviderCallMetadata::new(
            self.kind.clone(),
            model.clone(),
            selected.account.id().clone(),
            UpstreamTransport::new("http")
                .map_err(|_| unsent(Kind::ProviderInfrastructureUnavailable))?,
        )
        .with_credential_revision(selected.account.revision())
        .with_selection_observation(selection)
        .with_default_reasoning_effort(selected.reasoning_effort.filter(|_| {
            let Operation::Generate(generate) = operation else {
                return false;
            };
            let body = generate.protocol_payload().body();
            // 自定义思考配置（包括只给 budget）不再继承体验的默认档位
            !["generationConfig", "generation_config"]
                .into_iter()
                .any(|key| {
                    body.get(key).is_some_and(|config| {
                        config.get("thinkingConfig").is_some()
                            || config.get("thinking_config").is_some()
                    })
                })
                && !native_api
        }))
        .with_account_snapshot(Some(selected.snapshot));
        let cancellation = ctx.cancellation().clone();
        let deadline = ctx.deadline();
        let started_at = ctx.timing_started_at();
        let records_account_feedback = ctx
            .account_eligibility()
            .allows_account_state_mutation(selected.account.enabled());
        let stats = records_account_feedback.then(|| self.feedback.clone());
        let feedback = self.clone();
        let pricing = crate::billing::effective_pricing(
            model.as_str(),
            ctx.pricing()
                .get(self.kind.as_str())
                .and_then(|models| models.get(model.as_str())),
        );
        let account_switch = selected.affinity_relation == AccountRelation::Different
            || ctx
                .account_state_owner()
                .is_some_and(|owner| !owner.matches(&self.kind, selected.account.id()));
        let relation = ctx
            .state_owner_relation(&self.kind, selected.account.id(), None)
            .or_binding(selected.affinity_relation);
        let ctx = ctx.with_account_relation(relation);
        let terminal_context = ctx.clone();
        ctx.execute_middleware(
            operation.clone(),
            self.kind.clone(),
            Some(model.as_str().to_owned()),
            selected.account.id().clone(),
            Box::new(move |operation, headers| Box::pin(async move {
                let requests_search = operation.requires_web_search() || (search && operation.is_native_web_search());
                if requests_search != search {
                    return Err(ProviderError::invalid_request("Middleware changed the required web search after model selection."));
                }
                let (operation, translator, count_translator) = if matches!(operation, Operation::CountTokens(_)) {
                    let (operation, translator) = super::count::prepare(operation, &terminal_context, native_api.then_some(model.as_str()))?;
                    (operation, None, translator)
                } else {
                    let session = affinity.as_ref().filter(|_| !native_api);
                    let replay = session.filter(|_| operation.protocol() == CHAT_PROTOCOL && model.as_str().starts_with("gemini-") && !search)
                        .and_then(|session| selected.route.as_ref().map(|route| super::chat_replay::Replay::new(feedback.replay.clone(), session, &selected.account, &route.replay_scope(feedback.origin.as_str()))));
                    let (operation, translator) = super::chat::prepare(operation, &terminal_context, session, replay)?;
                    (operation, translator, None)
                };
                let headers = crate::transport::request_headers(
                    &operation, headers, account_switch, profile.passthrough, native_api,
                );
                let policy = feedback.accounts.outbound_policy();
                let resource = match &selected.material {
                    crate::credential::Authentication::OAuth(_) => Resource::OAuth(
                        feedback.clients.client(policy, &feedback.origin, &selected.account, &profile, &headers)?,
                    ),
                    crate::credential::Authentication::ApiKey(material) => Resource::GenAi(
                        feedback.clients.genai(policy, material.base_url.clone(), &selected.account, &headers)?,
                    ),
                };
                if operation.protocol() != GENAI_PROTOCOL {
                    return Err(unsent(Kind::Unsupported));
                }
                let (counted, stream, pricing) = match &operation {
                    Operation::Generate(generate) => {
                        let payload = generate.protocol_payload();
                        (false, payload.context().get("stream").and_then(serde_json::Value::as_bool).unwrap_or(false),
                            pricing.filter(|_| crate::billing::supports_pricing_fields(payload.body())))
                    }
                    Operation::CountTokens(_) => (true, false, None),
                    _ => return Err(unsent(Kind::Unsupported)),
                };
                let body = operation.middleware_body().map_err(|_| unsent(Kind::InvalidRequest))?;
                let translated_chat = translator.is_some();
                let native_error = !translated_chat && count_translator.is_none();
                let events = async_stream::try_stream! {
                    if cancellation.is_cancelled() {
                        Err(unsent(Kind::Cancelled))?;
                    }
                    if deadline.is_elapsed() {
                        Err(unsent(Kind::Timeout))?;
                    }
                    let error_token = selected.material.token().to_owned();
                    let quota_started_at = std::time::SystemTime::now();
                    let record_failure = async |error, before_output: bool| {
                        let error = match terminal_context.account_eligibility() {
                            AccountEligibilityPolicy::BypassForDiagnostic => crate::transport::connection_test_error(error, &error_token),
                            AccountEligibilityPolicy::Enforce => crate::transport::client_error(error, &error_token, native_error),
                            _ => error,
                        };
                        let recover = before_output && !native_api
                            && terminal_context.account_eligibility() == AccountEligibilityPolicy::Enforce
                            && !terminal_context.credential_recovery_attempted()
                            && !terminal_context.cancellation().is_cancelled()
                            && !deadline.is_elapsed();
                        feedback.record_failure(&selected.account, &model, records_account_feedback,
                            recover.then_some(error_token.as_str()), error).await
                    };
                    let response = tokio::select! {
                        biased;
                        _ = cancellation.cancelled() => Err(ProviderError::new(Kind::Cancelled, UpstreamSendState::Ambiguous)),
                        _ = deadline.wait() => Err(ProviderError::new(Kind::Timeout, UpstreamSendState::Ambiguous)),
                        response = async {
                            let token = selected.material.token();
                            let resource = match &resource {
                                Resource::GenAi(resource) => {
                                    let action = if counted { "countTokens" } else if stream { "streamGenerateContent" } else { "generateContent" };
                                    return resource.execute(model.as_str(), token, &body, action, &headers).await.map(if counted { UpstreamResponse::Count } else { UpstreamResponse::Native });
                                }
                                Resource::OAuth(resource) => resource,
                            };
                            let discovered;
                            let route = match selected.route.as_ref() {
                                Some(route) => route,
                                None => {
                                    // 连接测试允许没有目录的账号，只在实际出站后做发现
                                    discovered = resource.discover(token, false).await?.route;
                                    &discovered
                                }
                            };
                            if counted {
                                return resource.count_tokens(route, token, &body, &headers).await.map(UpstreamResponse::Count);
                            }
                            let mode = if search {
                                crate::transport::GenerateMode::WebSearch
                            } else if translated_chat {
                                crate::transport::GenerateMode::Chat { stream }
                            } else {
                                crate::transport::GenerateMode::from(stream)
                            };
                            resource.generate(route, selected.account.plan_type(), crate::transport::Generation {
                                model: model.as_str(), token, body: &body, mode, headers: &headers,
                            }).await
                        } => response,
                    };
                    let response = match response {
                        Ok(response) => response,
                        Err(error) => Err(record_failure(error, true).await)?,
                    };
                    let context = crate::transport::ResponseContext {
                            stream, model: model.clone(), deadline, cancel: cancellation,
                            token: selected.material.into_token(), pricing, started_at,
                        };
                    let mut events = response.events(context);
                    let mut pending_credit = None;
                    let mut before_output = true;
                    while let Some(event) = events.next().await {
                        if let Ok(event) = &event
                            && records_account_feedback && !native_api
                            && let Some(credit) = crate::transport::account::remaining_credit(event)
                        {
                            pending_credit = Some(credit);
                        }
                        let completed = event.as_ref().ok().and_then(|event| event.canonical_facts().iter().find_map(|fact| match fact {
                            GatewayEvent::Completed(meta) => Some(meta),
                            _ => None,
                        }));
                        if (event.is_err() || completed.is_some()) && let Some(credit) = pending_credit.take() {
                            // 正文立即交付，只在终态前合并一次余额写入，不创建脱离请求的任务
                            let _ = tokio::time::timeout(
                                std::time::Duration::from_millis(100),
                                feedback.quota.record_credit(&selected.account, &credit, quota_started_at),
                            ).await;
                        } else if records_account_feedback && !native_api && !counted && !search
                            && terminal_context.is_diagnostic_required_account()
                            && matches!(completed.and_then(|meta| meta.finish_reason()), Some(FinishReason::Stop | FinishReason::Length | FinishReason::ToolCall))
                        {
                            // 只有指定账号的诊断能绕过分组拒绝，普通请求成功无需额外读写
                            let _ = tokio::time::timeout(
                                std::time::Duration::from_millis(100),
                                feedback.quota.record_successful_probe(&selected.account, model.as_str(), quota_started_at),
                            ).await;
                        }
                        let event = match event {
                            Ok(event) => event,
                            Err(error) => Err(record_failure(error, before_output).await)?,
                        };
                        before_output = false;
                        yield event;
                    }
                };
                let stream = ProviderStream::new(metadata, Box::pin(events), guard);
                let stream = match translator {
                    Some(translator) => stream.with_native_response_translator(translator),
                    None => stream,
                };
                let stream = match count_translator {
                    Some(translator) => stream.with_native_response_translator(translator),
                    None => stream,
                };
                Ok(match stats {
                    Some(stats) => stream.with_account_feedback(stats),
                    None => stream,
                })
            })),
        ).await
    }
}
