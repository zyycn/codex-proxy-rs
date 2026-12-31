//! 推理响应携带的额度观察合并与 Provider 快照规范化

use super::*;
use crate::transport::CodexRateLimitObservation;

impl CodexCredentialQuotaService {
    /// 把成功推理响应中采集的结构化限流观察合并后单次落库
    pub async fn synchronize_passive_rate_limits(
        &self,
        account: &ProviderAccount,
        observations: &[CodexRateLimitObservation],
    ) -> Result<bool, CodexCredentialQuotaError> {
        self.synchronize_passive_rate_limits_with_usage(account, observations, true, None)
            .await
    }

    pub(crate) async fn synchronize_passive_rate_limits_with_usage(
        &self,
        account: &ProviderAccount,
        observations: &[CodexRateLimitObservation],
        request_used_quota: bool,
        credit_probe: Option<QuotaState>,
    ) -> Result<bool, CodexCredentialQuotaError> {
        if account.authentication_kind() != crate::credential::CODEX_AUTHENTICATION_KIND_OAUTH
            || observations.is_empty()
        {
            return Ok(false);
        }
        for attempt in 0..QUOTA_MERGE_ATTEMPTS {
            let account = match self.quota_merge_account(account, attempt).await {
                Err(CodexCredentialQuotaError::RevisionConflict) => return Ok(false),
                result => result?,
            };
            let existing = self
                .store
                .get_quotas(std::slice::from_ref(account.id()))
                .await?
                .into_iter()
                .find(|observation| {
                    observation.account_id == *account.id()
                        && observation.expected_revision == account.revision()
                });
            let merge_base = QuotaMergeBase {
                observed_at: existing.as_ref().map(|obs| obs.observed_at),
            };
            let prior = existing
                .as_ref()
                .map_or_else(|| account.quota(), |obs| obs.state);
            let mut general_at = existing.as_ref().and_then(document::general_observed_at);
            // 具名桶可以先写入，迟到的响应只补通用桶，不能回退套餐、点数或访问结论
            let pending = pending_observations(observations, existing.as_ref());
            if pending.is_empty() {
                return Ok(false);
            }
            let previous = existing.as_ref().and_then(quota_snapshot_from_observation);
            let mut quota = existing
                .map(|observation| observation.quota.into_inner())
                .unwrap_or_default();
            // 同一条流可能跨越午夜或周重置，逐条确认后再推进观测时间
            let mut has_quota_facts = false;
            let mut observed_plan = None;
            let mut fresh_credits = false;
            let mut general_state = None;
            let mut snapshot = None;
            for observation in pending {
                let at = observation.observed_at;
                let delayed = Some(at) < merge_base.observed_at;
                let limits = &observation.rate_limits;
                let used_at = request_used_quota.then_some(at);
                let last = snapshot.as_ref().or(previous.as_ref());
                let update = merge_passive_quota(&mut quota, limits, used_at, delayed, last)?;
                if update.stale_general && !update.named {
                    continue;
                }
                if !delayed && !update.stale_general {
                    fresh_credits |= limits.credits.is_some();
                    if let Some(plan) = limits.plan_type.as_deref().filter(|plan| {
                        !plan.trim().is_empty() && !plan.trim().eq_ignore_ascii_case("unknown")
                    }) {
                        observed_plan = Some(plan);
                    }
                }
                has_quota_facts |= update.general || update.named;
                if !has_quota_facts && previous.is_none() {
                    continue;
                }
                let mut current = parse_account_quota_snapshot(
                    account.id().clone(),
                    account.revision(),
                    at,
                    &quota,
                )?;
                if update.general {
                    general_at = Some(at);
                    general_state = Some(current.quota());
                    current.record_weekly_usage(last, self.timezone, &mut quota);
                } else if let Some(last) = last {
                    current.retain_weekly_usage(last);
                }
                current.retain_limit_evidence(account.quota_settings(), last, &mut quota);
                snapshot = Some(current);
            }
            let Some(snapshot) = snapshot else {
                return Ok(false);
            };
            let latest = snapshot.observed_at();
            let observed_at = merge_base
                .observed_at
                .map_or(latest, |base| base.max(latest));
            document::record_general_time(&mut quota, observed_at, general_at);
            let plan_type = observed_account_plan(account.plan_type(), observed_plan);
            // 资格在领取时确定，响应跨过窗口重置仍可确认点数，但不能覆盖在途期间的新结论
            let state = if credit_probe.is_some_and(|claimed| claimed != prior) {
                prior
            } else {
                passive_access(
                    &snapshot,
                    prior,
                    general_state,
                    fresh_credits
                        && (general_state.is_some()
                            || (credit_probe.is_some() && request_used_quota)),
                    account.auto_use_quota_credits(),
                )
            };
            if latest < observed_at && state.observed_at() <= prior.observed_at() {
                return Ok(false);
            }
            let outcome = self
                .store
                .compare_and_swap_quota(QuotaObservation {
                    merge_base: Some(merge_base),
                    quota_pause: Some(snapshot.pause_decision(account.quota_settings(), prior)),
                    expected_connection: None,
                    plan_type,
                    account_id: account.id().clone(),
                    expected_revision: account.revision(),
                    quota: OpaqueProviderData::new(quota),
                    observed_at,
                    state,
                })
                .await?;
            if outcome == QuotaWriteOutcome::Conflict {
                continue;
            }
            if has_quota_facts || state != prior {
                self.scheduling.observe(
                    &snapshot
                        .with_observed_at(observed_at)
                        .with_quota_state(state),
                );
            }
            return Ok(true);
        }
        Ok(false)
    }
}

fn pending_observations<'a>(
    observations: &'a [CodexRateLimitObservation],
    current: Option<&QuotaObservation>,
) -> Vec<&'a CodexRateLimitObservation> {
    let mut pending: Vec<_> = observations
        .iter()
        .filter(|observation| {
            let at = observation.observed_at;
            current.is_none_or(|current| {
                at > current.observed_at
                    || (observation
                        .rate_limits
                        .limits
                        .contains_key(DEFAULT_CODEX_LIMIT_ID)
                        && !default_limit_is_named_alias(&observation.rate_limits)
                        && document::can_merge_delayed_general(current, at))
            })
        })
        .collect();
    pending.sort_by_key(|observation| observation.observed_at);
    pending
}

fn passive_access(
    snapshot: &CodexAccountQuotaSnapshot,
    prior: QuotaState,
    general: Option<QuotaState>,
    fresh_credits: bool,
    credits_enabled: bool,
) -> QuotaState {
    let credit_access = prior.evidence() == Some(QuotaEvidence::CreditsAvailable);
    // 具名桶和元数据不改变套餐结论，点数不能再用时仍须撤销原先仅凭点数的放行
    let subscription = match general {
        // 探测再次读到同一耗尽窗口时保留原批次，避免响应本身又产生一次探测机会
        Some(state) if state.is_exhausted() && prior.is_exhausted() && credits_enabled => prior,
        Some(state) if state.is_exhausted() => state,
        Some(state)
            if state.access() != QuotaAccessState::Unknown
                || !(credit_access || prior.is_exhausted()) =>
        {
            QuotaState::allowed(state.observed_at().unwrap_or(snapshot.observed_at()))
        }
        _ if credit_access => QuotaState::exhausted(
            QuotaEvidence::AccountLimitReached,
            snapshot.observed_at(),
            prior.reset_at(),
        ),
        _ => prior,
    };
    // 套餐刚耗尽时不能拿合并快照里的旧余额作为首次放行依据
    snapshot.access_with_credits(
        subscription,
        credits_enabled && (credit_access || fresh_credits),
    )
}

pub(crate) fn response_used_quota_credits(parsed: &ParsedRateLimits) -> bool {
    // 只认本次响应的活动额度桶；其他桶触顶或仅有点数余额都不足以标记
    let active = parsed
        .active_limit
        .as_ref()
        .and_then(|key| parsed.limits.get(key));
    active.is_some_and(|limit| limit.limit_reached == Some(true) && limit.allowed == Some(false))
        && parsed
            .credits
            .as_ref()
            .is_some_and(snapshot::credits_available)
}

pub(crate) fn observed_quota_window(
    parsed: &ParsedRateLimits,
    key: &str,
) -> Option<CodexQuotaWindow> {
    // 只解释本次响应，不借用当前快照补全旧观测或把具名桶镜像当作账号额度
    let mut quota = Map::new();
    merge_passive_quota(&mut quota, parsed, None, false, None).ok()?;
    snapshot::quota_windows(&quota)
        .ok()?
        .into_iter()
        .find(|window| window.key() == key)
}

#[derive(Default)]
struct PassiveUpdate {
    general: bool,
    named: bool,
    stale_general: bool,
}

fn merge_passive_quota(
    quota: &mut Map<String, Value>,
    rate_limits: &ParsedRateLimits,
    used_at: Option<SystemTime>,
    general_only: bool,
    previous: Option<&CodexAccountQuotaSnapshot>,
) -> Result<PassiveUpdate, CodexCredentialQuotaError> {
    let mut update = PassiveUpdate::default();
    let mut snapshots = RateLimitSnapshotsByLimitId::take_from_document(quota);
    let default_is_named_alias = default_limit_is_named_alias(rate_limits);
    let mut resolved_limit_ids = BTreeMap::new();
    for (wire_limit_id, details) in &rate_limits.limits {
        // HTTP 与 WebSocket 都可能把活动具名桶镜像为默认 `codex` 窗口
        // 同一 wire 观察里存在相同具名事实时丢弃镜像，不触碰 core 桶
        if wire_limit_id == DEFAULT_CODEX_LIMIT_ID && default_is_named_alias {
            continue;
        }
        let Some(limit_id) = snapshots.resolve_limit_id(details) else {
            continue;
        };
        if general_only && limit_id != DEFAULT_CODEX_LIMIT_ID {
            continue;
        }
        let Some(rate_limit) = passive_rate_limit_snapshot(details) else {
            continue;
        };
        if limit_id == DEFAULT_CODEX_LIMIT_ID {
            // 同一次通用桶观测的访问结论和窗口不能拆分，独立具名桶仍可更新
            if let Some(previous) = previous
                && previous.regresses_weekly_window(&rate_limit)?
            {
                update.stale_general = true;
                continue;
            }
            update.general = true;
        } else {
            update.named = true;
        }
        snapshots.upsert(&limit_id, details, rate_limit);
        resolved_limit_ids.insert(wire_limit_id.as_str(), limit_id);
    }

    if update.stale_general && !update.named {
        snapshots.write_to_document(quota);
        return Ok(update);
    }
    let active_limit = rate_limits
        .active_limit
        .as_deref()
        .and_then(|wire_limit_id| {
            resolved_limit_ids.get(wire_limit_id).cloned().or_else(|| {
                (!rate_limits.limits.contains_key(wire_limit_id)).then(|| wire_limit_id.to_owned())
            })
        })
        .or_else(|| resolved_limit_ids.get(DEFAULT_CODEX_LIMIT_ID).cloned());
    if let Some(active_limit) = active_limit.filter(|_| {
        !general_only
            || rate_limits
                .active_limit
                .as_deref()
                .is_none_or(|active| active == DEFAULT_CODEX_LIMIT_ID)
    }) {
        if let Some(used_at) = used_at {
            let usage = quota
                .entry(super::BUCKET_USAGE_FIELD)
                .or_insert_with(|| serde_json::json!({}));
            if let Some(usage) = usage.as_object_mut() {
                usage.insert(
                    active_limit.clone(),
                    serde_json::json!(chrono::DateTime::<chrono::Utc>::from(used_at)),
                );
            }
        }
        if !general_only {
            quota.insert("active_limit".to_owned(), Value::String(active_limit));
        }
    }
    if !general_only && !update.stale_general {
        merge_passive_metadata(quota, rate_limits);
    }
    snapshots.write_to_document(quota);
    Ok(update)
}

fn merge_passive_metadata(quota: &mut Map<String, Value>, rate_limits: &ParsedRateLimits) {
    if let Some(plan_type) = rate_limits.plan_type.as_ref() {
        quota.insert("plan_type".to_owned(), Value::String(plan_type.clone()));
    }
    if let Some(promo_message) = rate_limits.promo_message.as_ref() {
        quota.insert(
            "promo_message".to_owned(),
            Value::String(promo_message.clone()),
        );
    }
    if let Some(reached_type) = rate_limits.rate_limit_reached_type.as_ref() {
        quota.insert(
            "rate_limit_reached_type".to_owned(),
            Value::String(reached_type.clone()),
        );
    }
    if let Some(reached) = rate_limits.spend_control_reached {
        quota.insert(
            "spend_control".to_owned(),
            serde_json::json!({"reached": reached}),
        );
    }
    if rate_limits.credits.is_some() || rate_limits.overage_limit_reached.is_some() {
        let mut value = quota
            .remove("credits")
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default();
        if let Some(reached) = rate_limits.overage_limit_reached {
            value.insert("overage_limit_reached".to_owned(), Value::Bool(reached));
        }
        if let Some(credits) = rate_limits.credits.as_ref() {
            // 同一份点数标记整体替换，不能从上一份观测补出无限额度或余额
            for (key, flag) in [
                ("has_credits", credits.has_credits),
                ("unlimited", credits.unlimited),
            ] {
                if let Some(flag) = flag {
                    value.insert(key.to_owned(), Value::Bool(flag));
                } else {
                    value.remove(key);
                }
            }
            if let Some(balance) = credits.balance.as_ref() {
                value.insert("balance".to_owned(), Value::String(balance.clone()));
            } else {
                value.remove("balance");
            }
        }
        quota.insert("credits".to_owned(), Value::Object(value));
    }
}

fn default_limit_is_named_alias(rate_limits: &ParsedRateLimits) -> bool {
    let Some(default_primary) = rate_limits
        .limits
        .get(DEFAULT_CODEX_LIMIT_ID)
        .and_then(|details| details.primary)
    else {
        return false;
    };
    rate_limits.limits.iter().any(|(limit_id, details)| {
        limit_id != DEFAULT_CODEX_LIMIT_ID && details.primary == Some(default_primary)
    })
}

fn passive_rate_limit_snapshot(details: &RateLimitDetails) -> Option<Map<String, Value>> {
    // 响应头的窗口属于同一次上游观测；跨响应合并会制造不存在的额度窗口
    let mut snapshot = Map::new();
    if let Some(allowed) = details.allowed {
        snapshot.insert("allowed".to_owned(), Value::Bool(allowed));
    }
    if let Some(limit_reached) = details.limit_reached {
        snapshot.insert("limit_reached".to_owned(), Value::Bool(limit_reached));
    }
    for (field, window) in [
        ("primary_window", details.primary),
        ("secondary_window", details.secondary),
    ] {
        let Some(window) = window else {
            continue;
        };
        snapshot.insert(
            field.to_owned(),
            Value::Object(passive_rate_limit_window(window)),
        );
    }
    (!snapshot.is_empty()).then_some(snapshot)
}

fn passive_rate_limit_window(window: RateLimitWindow) -> Map<String, Value> {
    let mut snapshot = Map::new();
    if let Some(number) = serde_json::Number::from_f64(window.used_percent) {
        snapshot.insert("used_percent".to_owned(), Value::Number(number));
    }
    if let Some(seconds) = window
        .window_minutes
        .and_then(|minutes| minutes.checked_mul(60))
    {
        snapshot.insert("limit_window_seconds".to_owned(), Value::from(seconds));
    }
    if let Some(reset_at) = window.reset_at {
        snapshot.insert("reset_at".to_owned(), Value::from(reset_at));
    }
    snapshot
}
