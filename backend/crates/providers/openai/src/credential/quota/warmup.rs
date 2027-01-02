//! 账号额度窗口预热与完成事件校验

use super::*;
use crate::transport::CodexRateLimitObservation;
use gateway_core::provider_ports::WarmupPrompts;

enum WarmupDecision<'a> {
    Ready,
    Active(&'a CodexQuotaWindow),
    Exhausted(Option<&'a CodexQuotaWindow>),
}

pub(super) fn warmup_account_is_available(account: &ProviderAccount) -> bool {
    account.authentication_kind() == crate::credential::CODEX_AUTHENTICATION_KIND_OAUTH
        && account.enabled()
        && matches!(
            account.credential_state(),
            CredentialState::Unknown | CredentialState::Ready
        )
}

fn warmup_decision(
    snapshot: &CodexAccountQuotaSnapshot,
    now: chrono::DateTime<chrono::Utc>,
) -> WarmupDecision<'_> {
    if snapshot.quota().is_exhausted() {
        return WarmupDecision::Exhausted(None);
    }
    if let Some(window) = snapshot.windows().iter().find(|window| {
        window.is_account_wide()
            && window.kind() == CodexQuotaWindowKind::Weekly
            && window.limit_reached()
    }) {
        return WarmupDecision::Exhausted(Some(window));
    }

    // 0% 可能取整，也可能属于空闲窗口；倒计时差值不能证明活跃
    // 对缺少明确活跃证据的账号允许一次轻量预热
    if let Some(window) = snapshot.windows().iter().find(|window| {
        window.is_account_wide()
            && window.kind() == CodexQuotaWindowKind::ShortTerm
            && window.used_percent().is_some_and(|used| used > 0.0)
            && window
                .reset_at()
                .is_some_and(|reset| reset > now + chrono::Duration::minutes(30))
    }) {
        return WarmupDecision::Active(window);
    }
    WarmupDecision::Ready
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WarmupTerminal {
    Missing,
    Completed,
    Failed,
}

fn observe_warmup_events(events: Vec<SseEvent>, terminal: &mut WarmupTerminal) {
    for event in events {
        let parsed = serde_json::from_str::<Value>(&event.data).ok();
        let kind = parsed
            .as_ref()
            .and_then(|data| data.get("type"))
            .and_then(Value::as_str)
            .or(event.event.as_deref());
        match kind {
            Some("response.completed") => {
                // 只有明确完成的响应才算预热成功；失败事件即使随后出现完成帧也优先
                if *terminal != WarmupTerminal::Failed {
                    *terminal = if parsed.is_some()
                        && parsed
                            .as_ref()
                            .and_then(|data| data.pointer("/response/status"))
                            .and_then(Value::as_str)
                            .is_none_or(|status| status == "completed")
                    {
                        WarmupTerminal::Completed
                    } else {
                        WarmupTerminal::Failed
                    };
                }
            }
            Some("response.failed" | "response.incomplete" | "error") => {
                *terminal = WarmupTerminal::Failed;
            }
            _ => {}
        }
    }
}

async fn consume_warmup_sse(
    response: &mut CodexBackendStreamingResponse,
) -> Result<(), &'static str> {
    let mut decoder = SseEventDecoder::default();
    let mut terminal = WarmupTerminal::Missing;
    let mut received_bytes = 0usize;
    while let Some(chunk) = response.body.next().await {
        let chunk = chunk.map_err(|_| "stream_read_failed")?;
        received_bytes = received_bytes.saturating_add(chunk.len());
        if received_bytes > WARMUP_STREAM_MAX_BYTES {
            return Err("stream_size_limit_exceeded");
        }
        let events = decoder.push(&chunk).map_err(|_| "invalid_sse")?;
        observe_warmup_events(events, &mut terminal);
        if terminal == WarmupTerminal::Completed
            && let Some(final_chunk) = &response.final_chunk
        {
            final_chunk.finish(&mut response.body);
        }
        if terminal != WarmupTerminal::Missing {
            break;
        }
    }
    if terminal == WarmupTerminal::Missing {
        observe_warmup_events(decoder.finish().map_err(|_| "invalid_sse")?, &mut terminal);
    }
    match terminal {
        WarmupTerminal::Completed => Ok(()),
        WarmupTerminal::Missing => Err("completion_event_missing"),
        WarmupTerminal::Failed => Err("response_failed"),
    }
}

impl CodexCredentialQuotaService {
    pub(crate) fn parse_warmup_prompts(
        settings: &OpaqueProviderData,
    ) -> Result<WarmupPrompts, serde_json::Error> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields, rename_all = "camelCase")]
        struct Settings {
            #[serde(default)]
            warmup_prompts: WarmupPrompts,
        }

        serde_json::from_value::<Settings>(Value::Object(settings.expose_to_provider().clone()))
            .map(|settings| settings.warmup_prompts)
    }

    pub(super) async fn warmup_prompts(
        &self,
        account: &ProviderAccount,
    ) -> Result<WarmupPrompts, CodexCredentialQuotaError> {
        let settings = self
            .runtime_policy
            .load_provider_settings(account.provider())
            .await
            .map_err(|error| CodexCredentialQuotaError::Store {
                detail: error.to_string(),
            })?;
        settings
            .as_ref()
            .map_or_else(|| Ok(WarmupPrompts::default()), Self::parse_warmup_prompts)
            .map_err(|_| CodexCredentialQuotaError::InvalidCredentialData)
    }

    /// 批量预激活 OAuth 账号的 5h 配额滑动窗口
    pub async fn execute_warmup(
        &self,
        model: &str,
    ) -> Result<CodexWarmupSummary, CodexCredentialQuotaError> {
        let mut accounts = self.repository.list_for_provider(false).await?;
        accounts.retain(|account| warmup_account_is_available(account) && !account.quota_paused());
        let mut summary = CodexWarmupSummary::default();
        let Some(first) = accounts.first() else {
            return Ok(summary);
        };
        let prompts = self.warmup_prompts(first).await?;
        let account_ids = accounts
            .iter()
            .map(|account| account.id().clone())
            .collect::<Vec<_>>();
        let observed = self.store.get_quotas(&account_ids).await?;
        let observed_snapshots = observed
            .iter()
            .filter_map(|obs| {
                quota_snapshot_from_observation(obs)
                    .map(|snapshot| (obs.account_id.clone(), snapshot))
            })
            .collect::<BTreeMap<_, _>>();

        let client = self.global_profile_client().await?;

        for account in accounts {
            if account.quota().is_exhausted() {
                summary.skipped_exhausted += 1;
                tracing::info!(
                    account_id = %account.id(),
                    observed_at = ?account.quota().observed_at(),
                    reset_at = ?account.quota().reset_at(),
                    reason = "quota_exhausted",
                    "OpenAI account warmup skipped"
                );
                continue;
            }
            if let Some(snapshot) = observed_snapshots
                .get(account.id())
                .filter(|snapshot| snapshot.credential_revision() == account.revision())
            {
                let now = chrono::Utc::now();
                let skipped = match warmup_decision(snapshot, now) {
                    WarmupDecision::Ready
                        if self.already_warmed(&account, snapshot, now).await? =>
                    {
                        summary.skipped_active += 1;
                        Some((None, "already_warmed"))
                    }
                    WarmupDecision::Ready => None,
                    WarmupDecision::Active(window) => {
                        summary.skipped_active += 1;
                        Some((Some(window), "active_short_window"))
                    }
                    WarmupDecision::Exhausted(window) => {
                        summary.skipped_exhausted += 1;
                        Some((window, "quota_exhausted"))
                    }
                };
                if let Some((window, reason)) = skipped {
                    tracing::info!(
                        account_id = %account.id(),
                        observed_at = ?chrono::DateTime::<chrono::Utc>::from(snapshot.observed_at()),
                        window = window.map(CodexQuotaWindow::key),
                        window_seconds = window.and_then(CodexQuotaWindow::window_seconds),
                        used_percent = window.and_then(CodexQuotaWindow::used_percent),
                        reset_at = ?window.and_then(CodexQuotaWindow::reset_at),
                        reason,
                        "OpenAI account warmup skipped"
                    );
                    continue;
                }
            }

            if self.warmup_one(&account, model, &client, &prompts).await {
                summary.warmed_up += 1;
                self.record_scheduled_warmup_use(&account, chrono::Utc::now())
                    .await?;
            } else {
                summary.failed += 1;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }

        Ok(summary)
    }

    pub(super) async fn warmup_one(
        &self,
        account: &ProviderAccount,
        model: &str,
        client: &CodexBackendClient,
        prompts: &WarmupPrompts,
    ) -> bool {
        let mut summary = CodexWarmupSummary::default();
        let credential = match self.repository.load_runtime_credential(account).await {
            Ok(cred) => cred,
            Err(_) => {
                return false;
            }
        };
        let authorization = match credential.authentication.authorization_header() {
            Ok(auth) => auth,
            Err(_) => {
                return false;
            }
        };

        let mut body = Map::new();
        body.insert("model".to_owned(), Value::String(model.to_owned()));
        body.insert(
            "input".to_owned(),
            serde_json::json!([{
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": prompts.choose(getrandom::u64().unwrap_or_default())}]
            }]),
        );
        body.insert("stream".to_owned(), Value::Bool(true));
        body.insert("store".to_owned(), Value::Bool(false));
        body.insert(
            "service_tier".to_owned(),
            Value::String("default".to_owned()),
        );
        // 目录里各模型的最低档都是 low，none 会收到上游 error 终态并让整次预热记为失败
        body.insert("reasoning".to_owned(), serde_json::json!({"effort": "low"}));
        body.insert("text".to_owned(), serde_json::json!({"verbosity": "low"}));
        body.insert(
            "client_metadata".to_owned(),
            serde_json::json!({"x-codex-installation-id": credential.installation_id}),
        );

        let mut upstream_request = CodexResponsesRequest::from_body(body);
        upstream_request.apply_response_exclusion_defaults();
        let request_id = format!("warmup_{}", Uuid::now_v7().simple());
        let client_for_account = match credential
            .authentication
            .model_client_for_account(client, account)
        {
            Ok(c) => c,
            Err(error) => {
                tracing::warn!(account_id = %account.id(), error = %error, "warmup client for account failed");
                return false;
            }
        };
        let context = crate::transport::CodexRequestContext::auxiliary(
            authorization.expose_secret(),
            account.upstream_account_id(),
            &request_id,
            Some(&credential.installation_id),
        );

        // HTTP 200 只确认响应头；必须消费 SSE 直到终态才能确认预热结果和额度事件
        let attempt = tokio::time::timeout(WARMUP_REQUEST_TIMEOUT, async {
            let mut response = client_for_account
                .create_response_stream_http_sse(&mut upstream_request, context)
                .await
                .map_err(|_| "request_rejected")?;
            let terminal = consume_warmup_sse(&mut response).await;
            let mut observations = response
                .diagnostics
                .headers_observed_at
                .and_then(|observed_at| {
                    parse_rate_limit_headers(&response.rate_limit_headers).map(|rate_limits| {
                        CodexRateLimitObservation {
                            rate_limits,
                            observed_at,
                        }
                    })
                })
                .into_iter()
                .collect::<Vec<_>>();
            let rate_limit_updates = match response.rate_limit_updates.as_ref() {
                Some(updates) => std::mem::take(&mut *updates.lock().await),
                None => Vec::new(),
            };
            observations.extend(rate_limit_updates);
            Ok::<_, &'static str>((terminal, observations))
        })
        .await;
        match attempt {
            Ok(Ok((terminal, observations))) => {
                match terminal {
                    Ok(()) => {
                        // 被动额度同步会把成功请求的窗口事实标为可用，失败流不能复用该结论
                        if !observations.is_empty()
                            && let Err(error) = self
                                .synchronize_passive_rate_limits(account, &observations)
                                .await
                        {
                            tracing::warn!(account_id = %account.id(), error = %error, "OpenAI warmup rate-limit sync failed");
                        }
                        summary.warmed_up += 1;
                        tracing::info!(
                            account_id = %account.id(),
                            model,
                            "OpenAI account warmed up successfully"
                        );
                    }
                    Err(reason) => {
                        summary.failed += 1;
                        tracing::warn!(
                            account_id = %account.id(),
                            reason,
                            "OpenAI account warmup stream failed"
                        );
                    }
                }
            }
            Ok(Err(reason)) => {
                summary.failed += 1;
                tracing::warn!(
                    account_id = %account.id(),
                    reason,
                    "OpenAI account warmup request rejected by upstream"
                );
            }
            Err(_) => {
                summary.failed += 1;
                tracing::warn!(
                    account_id = %account.id(),
                    "OpenAI account warmup request timed out"
                );
            }
        }
        summary.warmed_up == 1
    }
}
