//! 快照/窗口解析、聚合、O(1) 滚动与调度信号
//!
//! Provider raw quota JSON 的唯一解析者：产出 [`CodexAccountQuotaSnapshot`]
//! 供服务编排层消费；`limit_reached` 是快照级事实，不能只从子窗口反推

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use gateway_core::account::duty::{ShiftUsage, WeeklyQuotaProgress};
use gateway_core::account::{
    AccountQuotaResetWindow, AccountQuotaSignals, CredentialRevision, ProviderAccountId,
    QuotaEvidence, QuotaObservation, QuotaResetPeriod, QuotaState,
};
use gateway_protocol::openai::events::{CreditsSnapshot, parse_credits_from_object};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::document::{
    DEFAULT_CODEX_LIMIT_ID, RATE_LIMITS_BY_LIMIT_ID, canonicalize_rate_limit_document,
};
use super::recovery::{QuotaRecovery, RECOVERY_FIELD};
use super::{CodexCredentialQuotaError, QUOTA_SCHEDULING_TTL};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodexQuotaFact {
    remaining_percent: Option<u8>,
    resets_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexQuotaWindowKind {
    ShortTerm,
    Weekly,
    Monthly,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexQuotaWindowRole {
    Primary,
    Secondary,
    Monthly,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CodexQuotaWindow {
    key: String,
    source: String,
    account_wide: bool,
    /// 上游提供的限流桶名称（`metered_feature`/`limit_name`/`limitId`）；用于非核心桶的展示前缀
    limit_name: Option<String>,
    kind: CodexQuotaWindowKind,
    role: CodexQuotaWindowRole,
    window_seconds: Option<u64>,
    used_percent: Option<f64>,
    reset_at: Option<DateTime<Utc>>,
    limit_reached: bool,
}

impl CodexQuotaWindow {
    #[must_use]
    pub fn key(&self) -> &str {
        &self.key
    }

    #[must_use]
    pub fn source(&self) -> &str {
        &self.source
    }

    /// 该窗口是否覆盖账号全部 Codex 请求，可使用账号级本地用量聚合
    #[must_use]
    pub const fn is_account_wide(&self) -> bool {
        self.account_wide
    }

    #[must_use]
    pub fn limit_name(&self) -> Option<&str> {
        self.limit_name.as_deref()
    }

    #[must_use]
    pub const fn kind(&self) -> CodexQuotaWindowKind {
        self.kind
    }

    #[must_use]
    pub const fn role(&self) -> CodexQuotaWindowRole {
        self.role
    }

    #[must_use]
    pub const fn window_seconds(&self) -> Option<u64> {
        self.window_seconds
    }

    #[must_use]
    pub const fn used_percent(&self) -> Option<f64> {
        self.used_percent
    }

    #[must_use]
    pub const fn reset_at(&self) -> Option<DateTime<Utc>> {
        self.reset_at
    }

    /// 该窗口是否已触顶（`limit_reached` 或 `used_percent >= 100`）
    #[must_use]
    pub fn limit_reached(&self) -> bool {
        self.limit_reached || self.used_percent.is_some_and(|used| used >= 100.0)
    }
}

/// 额度桶边界与使用时间保留亚秒精度，读取时兼容已有整秒记录
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub(super) struct BucketTimestamp(pub(super) DateTime<Utc>);

impl<'de> Deserialize<'de> for BucketTimestamp {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Stored {
            Precise(DateTime<Utc>),
            Seconds(i64),
        }
        match Stored::deserialize(deserializer)? {
            Stored::Precise(at) => Ok(Self(at)),
            Stored::Seconds(at) => DateTime::from_timestamp(at, 0)
                .map(Self)
                .ok_or_else(|| serde::de::Error::custom("invalid bucket use timestamp")),
        }
    }
}

// 局部响应可能暂时没有周窗口，周期边界随同一份排班读数保留
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
struct WeeklyReading {
    #[serde(flatten)]
    progress: WeeklyQuotaProgress,
    // 上游未给出时间时写入 null，缺少字段的进度不参与排班
    #[serde(deserialize_with = "Option::deserialize")]
    reset_at: Option<DateTime<Utc>>,
}

// 同一周期的重置时间可能有秒级偏差
const WEEKLY_RESET_TOLERANCE: chrono::Duration = chrono::Duration::minutes(1);

#[derive(Debug, Clone, PartialEq)]
pub struct CodexAccountQuotaSnapshot {
    account_id: ProviderAccountId,
    credential_revision: CredentialRevision,
    observed_at: SystemTime,
    plan_type: Option<String>,
    credits: Option<CreditsSnapshot>,
    credit_restricted: bool,
    fact: CodexQuotaFact,
    quota: QuotaState,
    windows: Vec<CodexQuotaWindow>,
    unconfirmed_limits: BTreeMap<String, f64>,
    weekly_progress: BTreeMap<String, WeeklyReading>,
    pub(super) last_used_at: BTreeMap<String, BucketTimestamp>,
    pub(super) recovery: Option<QuotaRecovery>,
}

impl CodexAccountQuotaSnapshot {
    fn weekly_readings(&self) -> impl Iterator<Item = (&CodexQuotaWindow, f64)> {
        self.windows
            .iter()
            .filter(|w| w.is_account_wide() && w.kind() == CodexQuotaWindowKind::Weekly)
            .filter(|w| {
                w.reset_at()
                    .is_none_or(|end| SystemTime::from(end) > self.observed_at)
            })
            .filter_map(|w| Some((w, w.used_percent()?)))
    }

    pub(crate) fn shift_usage(&self) -> Option<ShiftUsage> {
        let now = SystemTime::now();
        self.weekly_readings()
            .filter(|(w, _)| {
                w.reset_at().is_some() || quota_window_ttl(w, self.observed_at, now).is_some()
            })
            .filter_map(|(window, _)| self.weekly_progress.get(window.key()))
            .map(|reading| reading.progress.usage())
            .max_by_key(|usage| usage.used_percent)
    }

    pub(super) fn regresses_weekly_window(
        &self,
        incoming: &Map<String, Value>,
    ) -> Result<bool, CodexCredentialQuotaError> {
        let mut windows = Vec::new();
        parse_rate_limit_windows(DEFAULT_CODEX_LIMIT_ID, true, None, incoming, &mut windows)?;
        Ok(windows
            .iter()
            .filter(|window| window.kind() == CodexQuotaWindowKind::Weekly)
            .any(|window| {
                // 快照中的窗口独立于排班进度，局部响应缺少周窗口时再看已记录的周期
                let previous = self
                    .windows
                    .iter()
                    .find(|prior| prior.key() == window.key())
                    .and_then(CodexQuotaWindow::reset_at)
                    .or_else(|| self.weekly_progress.get(window.key())?.reset_at);
                previous
                    .zip(window.reset_at())
                    .is_some_and(|(last, end)| last - end > WEEKLY_RESET_TOLERANCE)
            }))
    }

    pub(super) fn retain_weekly_usage(&mut self, previous: &Self) {
        self.weekly_progress.clone_from(&previous.weekly_progress);
    }

    pub(super) fn record_weekly_usage(
        &mut self,
        previous: Option<&Self>,
        timezone: gateway_core::time::DeploymentTimeZone,
        document: &mut Map<String, Value>,
    ) {
        // 缺少周窗口的局部响应不能抹掉上次读数，否则下次会把这段消耗漏掉
        let mut current = BTreeMap::new();
        for (window, used) in self.weekly_readings() {
            let last = previous.and_then(|snapshot| snapshot.weekly_progress.get(window.key()));
            let prior_reset = last.and_then(|reading| reading.reset_at);
            let start = window
                .reset_at()
                .filter(|end| prior_reset.is_none_or(|prior| *end - prior > WEEKLY_RESET_TOLERANCE))
                .zip(window.window_seconds())
                .and_then(|(end, seconds)| {
                    end.checked_sub_signed(chrono::Duration::seconds(seconds as i64))
                });
            let progress = WeeklyQuotaProgress::observe(
                last.map(|reading| reading.progress),
                self.observed_at.into(),
                used,
                start,
                timezone,
            );
            current.insert(
                window.key().to_owned(),
                WeeklyReading {
                    progress,
                    reset_at: window.reset_at().or(prior_reset),
                },
            );
        }
        // 只有当前账号窗口需要留存，避免历史时长变化使文档持续增长
        if current.is_empty()
            && let Some(previous) = previous
        {
            current.clone_from(&previous.weekly_progress);
        }
        if !current.is_empty() {
            document.insert(
                super::WEEKLY_PROGRESS_FIELD.into(),
                serde_json::json!(current),
            );
        }
        self.weekly_progress = current;
    }

    pub(super) fn pause_decision(
        &self,
        limits: &gateway_core::account::AccountQuotaSettings,
        prior: QuotaState,
    ) -> gateway_core::account::QuotaPauseDecision {
        gateway_core::account::QuotaPauseDecision {
            limits: limits.clone(),
            expected_access_observed_at: prior.observed_at(),
            paused: self
                .limit_usage()
                .any(|(key, used)| limits.reached(key, Some(used))),
        }
    }

    pub(crate) fn limit_usage(&self) -> impl Iterator<Item = (&str, f64)> {
        self.windows
            .iter()
            .filter(|w| w.is_account_wide())
            .filter_map(|w| Some((w.key(), w.used_percent()?)))
            .chain(
                self.unconfirmed_limits
                    .iter()
                    .map(|(key, &used)| (key.as_str(), used)),
            )
    }

    /// 迟到的在途响应或不完整的刷新不能清除已确认的上限，只有对应窗口的新比例才能覆盖它
    pub(super) fn retain_limit_evidence(
        &mut self,
        limits: &gateway_core::account::AccountQuotaSettings,
        previous: Option<&Self>,
        document: &mut Map<String, Value>,
    ) {
        self.unconfirmed_limits = previous
            .into_iter()
            .flat_map(Self::limit_usage)
            .filter(|(key, used)| {
                limits.reached(key, Some(*used))
                    && !self.windows.iter().any(|w| {
                        w.is_account_wide() && w.key() == *key && w.used_percent().is_some()
                    })
            })
            .map(|(key, used)| (key.to_owned(), used))
            .collect();
        if self.unconfirmed_limits.is_empty() {
            document.remove(super::LIMIT_EVIDENCE_FIELD);
        } else {
            document.insert(
                super::LIMIT_EVIDENCE_FIELD.into(),
                serde_json::json!(self.unconfirmed_limits),
            );
        }
    }

    pub(super) fn denied_window(&self, state: QuotaState) -> Option<&CodexQuotaWindow> {
        let seconds = u64::from(state.limit_window_minutes()?) * 60;
        let mut matches = self
            .windows
            .iter()
            .filter(|window| window.is_account_wide() && window.window_seconds() == Some(seconds));
        let window = matches.next()?;
        matches.next().is_none().then_some(window)
    }

    #[must_use]
    pub const fn account_id(&self) -> &ProviderAccountId {
        &self.account_id
    }

    #[must_use]
    pub const fn credential_revision(&self) -> CredentialRevision {
        self.credential_revision
    }

    #[must_use]
    pub const fn observed_at(&self) -> SystemTime {
        self.observed_at
    }

    /// 上游额度响应明确返回的套餐；缺失时不推断账号级别
    #[must_use]
    pub fn plan_type(&self) -> Option<&str> {
        self.plan_type.as_deref()
    }

    /// 上游明确返回的点数事实；点数可用性独立于套餐窗口
    #[must_use]
    pub fn credits(&self) -> Option<&CreditsSnapshot> {
        self.credits.as_ref()
    }

    pub(super) fn access_with_credits(
        &self,
        subscription: QuotaState,
        enabled: bool,
    ) -> QuotaState {
        if enabled && subscription.is_exhausted() && self.credits_usable() {
            QuotaState::credits_only(self.observed_at, subscription.reset_at())
        } else {
            subscription
        }
    }

    pub(super) fn credits_usable(&self) -> bool {
        !self.credit_restricted && self.credits.as_ref().is_some_and(credits_available)
    }

    // 只接受通用套餐窗口触顶，不能将真实推理拒绝或单独的 allowed=false 当作探测机会
    // 合并快照可能保留先前的正余额，是否直接放行仍由本次观测决定
    pub(super) fn can_probe_credits(&self) -> bool {
        (self.quota.evidence() == Some(QuotaEvidence::AccountLimitReached)
            || self.legacy_subscription_limit())
            && !self.credit_restricted
            && !self.credits.as_ref().is_some_and(|credits| {
                credits.has_credits == Some(false) && credits.unlimited != Some(true)
            })
            && self.windows.iter().any(|window| {
                window.is_account_wide()
                    && window.limit_reached()
                    && quota_window_ttl(window, self.observed_at, SystemTime::now()).is_some()
            })
    }

    #[must_use]
    pub const fn fact(&self) -> CodexQuotaFact {
        self.fact
    }

    #[must_use]
    pub fn windows(&self) -> &[CodexQuotaWindow] {
        &self.windows
    }

    pub(super) fn earliest_used_window_reset(&self) -> Option<DateTime<Utc>> {
        self.windows()
            .iter()
            .filter(|window| {
                window.used_percent().is_some_and(|used| used > 0.0) || window.limit_reached()
            })
            .filter_map(CodexQuotaWindow::reset_at)
            .min()
    }

    #[must_use]
    pub const fn quota(&self) -> QuotaState {
        self.quota
    }

    /// 将已持久化的规范化事实覆盖到 raw JSON 展示快照上
    #[must_use]
    pub(crate) const fn with_quota_state(mut self, quota: QuotaState) -> Self {
        self.quota = quota;
        self
    }

    /// 只更新展示与调度使用的最后成功查询时间，保留既有额度事实
    #[must_use]
    pub(crate) const fn with_observed_at(mut self, observed_at: SystemTime) -> Self {
        self.observed_at = observed_at;
        self
    }
}

impl CodexQuotaFact {
    #[must_use]
    pub const fn remaining_percent(&self) -> Option<u8> {
        self.remaining_percent
    }

    #[must_use]
    pub const fn resets_at(&self) -> Option<DateTime<Utc>> {
        self.resets_at
    }
}

pub fn parse_codex_quota_usage(usage: &Value) -> Result<CodexQuotaFact, CodexCredentialQuotaError> {
    let object = canonicalize_rate_limit_document(
        usage
            .as_object()
            .cloned()
            .ok_or(CodexCredentialQuotaError::InvalidCredentialData)?,
    );
    parse_codex_quota_object(&object)
}

fn parse_codex_quota_object(
    object: &Map<String, Value>,
) -> Result<CodexQuotaFact, CodexCredentialQuotaError> {
    let mut aggregate = QuotaAggregate::default();
    for limit in canonical_rate_limits(object)? {
        aggregate.observe_rate_limit(limit.rate_limit)?;
    }
    // 点数与支出控制不换算成套餐剩余百分比，访问结论由账号快照统一判断
    if let Some(spend_control) = object.get("spend_control") {
        aggregate.observe_metadata_object(spend_control, "reached")?;
    }
    if let Some(credits) = object.get("credits") {
        aggregate.observe_metadata_object(credits, "overage_limit_reached")?;
    }
    if !aggregate.recognized {
        return Err(CodexCredentialQuotaError::InvalidCredentialData);
    }
    Ok(CodexQuotaFact {
        remaining_percent: aggregate.remaining_percent,
        resets_at: aggregate.resets_at,
    })
}

pub(crate) fn quota_snapshot_from_observation(
    observation: &QuotaObservation,
) -> Option<CodexAccountQuotaSnapshot> {
    let observed_at = observation.observed_at;
    let quota = &observation.quota;
    let mut snapshot = parse_account_quota_snapshot(
        observation.account_id.clone(),
        observation.expected_revision,
        observed_at,
        &canonicalize_rate_limit_document(quota.expose_to_provider().clone()),
    )
    .ok()?;
    if let Some(value) = quota.expose_to_provider().get(super::WEEKLY_PROGRESS_FIELD) {
        // 进度无效时仍保留额度与访问状态，等下一次有效观测重新计量
        snapshot.weekly_progress = serde_json::from_value(value.clone()).unwrap_or_default();
    } else {
        // 首次仅有原始额度时，当前用量作为起点
        snapshot.weekly_progress = snapshot
            .weekly_readings()
            .map(|(window, used)| {
                (
                    window.key().to_owned(),
                    WeeklyReading {
                        progress: WeeklyQuotaProgress::baseline(observed_at.into(), used),
                        reset_at: window.reset_at(),
                    },
                )
            })
            .collect();
    }
    // 归一化列是持久化权威事实；raw JSON 只负责 Provider 展示结构
    snapshot.quota = observation.state;
    Some(snapshot)
}

/// 缓存定期重读持久化事实，额度窗口独立按 reset 到期
/// 正常账号依赖被动同步，空闲超过缓存 TTL 不能把尚未重置的额度抹成未知
pub(crate) fn quota_projection_ttl(snapshot: &CodexAccountQuotaSnapshot) -> Option<Duration> {
    let now = SystemTime::now();
    snapshot
        .windows()
        .iter()
        .filter_map(|window| quota_window_ttl(window, snapshot.observed_at(), now))
        .min()
        // 新观测即使没有有效窗口，也要用“未知”替换此前缓存的排序信号
        .or_else(|| {
            QUOTA_SCHEDULING_TTL.checked_sub(
                now.duration_since(snapshot.observed_at())
                    .unwrap_or(Duration::ZERO),
            )
        })
        .filter(|ttl| !ttl.is_zero())
        .map(|ttl| ttl.min(QUOTA_SCHEDULING_TTL))
        .or_else(|| snapshot.shift_usage().map(|_| QUOTA_SCHEDULING_TTL))
}

fn quota_window_ttl(
    window: &CodexQuotaWindow,
    observed_at: SystemTime,
    now: SystemTime,
) -> Option<Duration> {
    let ttl = match window.reset_at() {
        Some(reset_at) => SystemTime::from(reset_at).duration_since(now).ok()?,
        // 没有明确窗口边界时，不能无限延长旧观测的有效期
        None => QUOTA_SCHEDULING_TTL
            .checked_sub(now.duration_since(observed_at).unwrap_or(Duration::ZERO))?,
    };
    (!ttl.is_zero()).then_some(ttl)
}

/// 从快照窗口派生容量排序事实；额度访问资格由 `QuotaState` 统一判断
pub(crate) fn scheduling_signals_from_snapshot(
    snapshot: &CodexAccountQuotaSnapshot,
) -> Option<AccountQuotaSignals> {
    let now = SystemTime::now();
    let shift_usage = snapshot.shift_usage();
    let mut remaining_rank: Option<u64> = None;
    let mut reset_at: Option<SystemTime> = None;
    let mut reset_windows = Vec::new();
    for window in &snapshot.windows {
        if quota_window_ttl(window, snapshot.observed_at(), now).is_none() {
            continue;
        }
        let window_reset_at = window.reset_at().map(SystemTime::from);
        let used_percent = window
            .used_percent()
            .filter(|used| used.is_finite() && (0.0..=100.0).contains(used));
        let window_rank = used_percent.map(|used| ((100.0 - used) * 100.0).round() as u64);
        if let Some(rank) = window_rank {
            remaining_rank = Some(remaining_rank.map_or(rank, |current| current.min(rank)));
        }
        if let Some(reset) = window_reset_at.filter(|reset| *reset > now) {
            reset_at = Some(reset_at.map_or(reset, |current| current.min(reset)));
            if window.is_account_wide() {
                let period = match window.kind() {
                    CodexQuotaWindowKind::ShortTerm => QuotaResetPeriod::FiveHour,
                    CodexQuotaWindowKind::Weekly => QuotaResetPeriod::Weekly,
                    CodexQuotaWindowKind::Monthly => QuotaResetPeriod::Monthly,
                    CodexQuotaWindowKind::Other => continue,
                };
                reset_windows.push(AccountQuotaResetWindow {
                    period,
                    reset_at: reset,
                    remaining_rank: window_rank,
                });
            }
        }
    }
    if remaining_rank.is_some() || reset_at.is_some() || shift_usage.is_some() {
        Some(
            AccountQuotaSignals::new(reset_at, remaining_rank)
                .with_shift_usage(shift_usage)
                .with_reset_windows(reset_windows),
        )
    } else {
        None
    }
}

pub(crate) fn parse_account_quota_snapshot(
    account_id: ProviderAccountId,
    credential_revision: CredentialRevision,
    observed_at: SystemTime,
    object: &Map<String, Value>,
) -> Result<CodexAccountQuotaSnapshot, CodexCredentialQuotaError> {
    let fact = parse_codex_quota_object(object)?;
    let mut windows = quota_windows(object)?;
    windows.sort_by(|left, right| {
        quota_source_order(left.source())
            .cmp(&quota_source_order(right.source()))
            .then_with(|| left.key.cmp(&right.key))
    });
    let quota = authoritative_quota_state(object, &windows, observed_at)?;
    let recovery = object
        .get(RECOVERY_FIELD)
        .map(|value| serde_json::from_value(value.clone()))
        .transpose()
        .map_err(|_| CodexCredentialQuotaError::InvalidCredentialData)?;
    Ok(CodexAccountQuotaSnapshot {
        account_id,
        credential_revision,
        observed_at,
        last_used_at: object
            .get(super::BUCKET_USAGE_FIELD)
            .and_then(Value::as_object)
            .map(|usage| {
                usage
                    .iter()
                    .filter_map(|(source, at)| {
                        Some((source.clone(), BucketTimestamp::deserialize(at).ok()?))
                    })
                    .collect()
            })
            .unwrap_or_default(),
        plan_type: object
            .get("plan_type")
            .and_then(Value::as_str)
            .map(str::to_owned),
        credits: object.get("credits").and_then(parse_credits_from_object),
        credit_restricted: credit_restricted(object),
        fact,
        quota,
        windows,
        weekly_progress: BTreeMap::new(),
        unconfirmed_limits: object
            .get(super::LIMIT_EVIDENCE_FIELD)
            .map(|v| serde_json::from_value(v.clone()))
            .transpose()
            .map_err(|_| CodexCredentialQuotaError::InvalidCredentialData)?
            .unwrap_or_default(),
        recovery,
    })
}

fn quota_source_order(source: &str) -> u8 {
    match source {
        "codex" => 0,
        "code_review" => 1,
        _ => 2,
    }
}

pub(super) fn credits_available(credits: &CreditsSnapshot) -> bool {
    credits.has_credits == Some(true) || credits.unlimited == Some(true)
}

fn credit_restricted(usage: &Map<String, Value>) -> bool {
    let credits = usage.get("credits");
    // 套餐耗尽不阻止点数支出，但不能绕过显式支出上限或工作区限制
    let spend_reached = usage
        .get("spend_control")
        .and_then(|spend| spend.get("reached"))
        .and_then(Value::as_bool)
        == Some(true);
    let other_limit_reached = usage
        .get("rate_limit_reached_type")
        .and_then(|reason| reason.as_str().or_else(|| reason.get("type")?.as_str()))
        .is_some_and(|reason| reason != "rate_limit_reached");
    let overage_reached = credits
        .and_then(|credits| credits.get("overage_limit_reached"))
        .and_then(Value::as_bool)
        == Some(true);
    spend_reached || other_limit_reached || overage_reached
}

/// 只有默认 `codex` 桶能提供账号级套餐访问结论，具名桶只保留展示事实
fn authoritative_quota_state(
    usage: &Map<String, Value>,
    windows: &[CodexQuotaWindow],
    observed_at: SystemTime,
) -> Result<QuotaState, CodexCredentialQuotaError> {
    let Some(rate_limit) = usage
        .get(RATE_LIMITS_BY_LIMIT_ID)
        .and_then(Value::as_object)
        .and_then(|limits| limits.get(DEFAULT_CODEX_LIMIT_ID))
    else {
        return Ok(QuotaState::observed_unknown(observed_at));
    };
    if rate_limit.is_null() {
        return Ok(QuotaState::observed_unknown(observed_at));
    }
    let rate_limit = rate_limit
        .as_object()
        .ok_or(CodexCredentialQuotaError::InvalidCredentialData)?;
    let allowed = optional_bool(rate_limit, "allowed")?;
    let top_level_reached = optional_bool(rate_limit, "limit_reached")?.unwrap_or(false);
    let window_reached = windows.iter().any(|window| {
        window.is_account_wide()
            && (window.limit_reached
                || (window.limit_reached()
                    && window
                        .reset_at()
                        .is_none_or(|reset| SystemTime::from(reset) > observed_at)))
    });
    let reset_at = windows
        .iter()
        .filter(|w| w.is_account_wide() && w.limit_reached())
        .filter_map(CodexQuotaWindow::reset_at)
        .min()
        .or_else(|| {
            windows
                .iter()
                .filter(|w| w.is_account_wide())
                .filter_map(CodexQuotaWindow::reset_at)
                .min()
        })
        .map(SystemTime::from);

    // 明确触顶的套餐窗口与只有拒绝信号的账号分开，后者不能用作点数探测依据
    if allowed == Some(false) && !window_reached {
        return Ok(QuotaState::exhausted(
            QuotaEvidence::ProviderDenied,
            observed_at,
            reset_at,
        ));
    }
    if top_level_reached || window_reached {
        return Ok(QuotaState::exhausted(
            QuotaEvidence::AccountLimitReached,
            observed_at,
            reset_at,
        ));
    }
    if allowed == Some(true) {
        return Ok(QuotaState::allowed(observed_at));
    }
    Ok(QuotaState::observed_unknown(observed_at))
}

/// 一个规范化后的限流桶，source 是上游的稳定 limit_id
struct CanonicalRateLimit<'a> {
    source: String,
    account_wide: bool,
    limit_name: Option<String>,
    rate_limit: &'a Value,
}

fn canonical_rate_limits(
    object: &Map<String, Value>,
) -> Result<Vec<CanonicalRateLimit<'_>>, CodexCredentialQuotaError> {
    let mut limits = Vec::new();
    let Some(by_limit_id) = object.get(RATE_LIMITS_BY_LIMIT_ID) else {
        return Ok(limits);
    };
    for (limit_id, rate_limit) in by_limit_id
        .as_object()
        .ok_or(CodexCredentialQuotaError::InvalidCredentialData)?
    {
        let item = rate_limit
            .as_object()
            .ok_or(CodexCredentialQuotaError::InvalidCredentialData)?;
        let source = item
            .get("limit_id")
            .and_then(Value::as_str)
            .unwrap_or(limit_id)
            .to_owned();
        let limit_name = item
            .get("limit_name")
            .and_then(Value::as_str)
            .map(str::to_owned);
        limits.push(CanonicalRateLimit {
            account_wide: is_codex_limit_id(&source),
            source,
            limit_name,
            rate_limit,
        });
    }
    Ok(limits)
}

fn is_codex_limit_id(value: &str) -> bool {
    value.trim().eq_ignore_ascii_case("codex")
}

pub(super) fn quota_windows(
    object: &Map<String, Value>,
) -> Result<Vec<CodexQuotaWindow>, CodexCredentialQuotaError> {
    let mut windows = Vec::new();
    for limit in canonical_rate_limits(object)? {
        parse_rate_limit_windows(
            &limit.source,
            limit.account_wide,
            limit.limit_name.as_deref(),
            limit
                .rate_limit
                .as_object()
                .ok_or(CodexCredentialQuotaError::InvalidCredentialData)?,
            &mut windows,
        )?;
    }
    Ok(windows)
}

fn parse_rate_limit_windows(
    source: &str,
    account_wide: bool,
    limit_name: Option<&str>,
    object: &Map<String, Value>,
    output: &mut Vec<CodexQuotaWindow>,
) -> Result<(), CodexCredentialQuotaError> {
    let start = output.len();
    for (name, role) in [
        ("primary_window", CodexQuotaWindowRole::Primary),
        ("secondary_window", CodexQuotaWindowRole::Secondary),
    ] {
        let Some(window) = object.get(name) else {
            continue;
        };
        if window.is_null() {
            continue;
        }
        let window = window
            .as_object()
            .ok_or(CodexCredentialQuotaError::InvalidCredentialData)?;
        let window_seconds = optional_positive_u64(window, "limit_window_seconds")?
            .or(optional_positive_u64(window, "window_seconds")?)
            .or(optional_positive_u64(window, "window_minutes")?
                .and_then(|minutes| minutes.checked_mul(60)));
        let used_percent = window
            .get("used_percent")
            .map(|value| {
                value
                    .as_f64()
                    .filter(|value| value.is_finite() && *value >= 0.0)
                    .map(|value| value.clamp(0.0, 100.0))
                    .ok_or(CodexCredentialQuotaError::InvalidCredentialData)
            })
            .transpose()?;
        let reset_at = window
            .get("reset_at")
            .map(|value| {
                value
                    .as_i64()
                    .filter(|value| *value > 0)
                    .and_then(|value| DateTime::<Utc>::from_timestamp(value, 0))
                    .ok_or(CodexCredentialQuotaError::InvalidCredentialData)
            })
            .transpose()?;
        let limit_reached = optional_bool(window, "limit_reached")?.unwrap_or(false);
        let kind = quota_window_kind(window_seconds);
        // 槽位不代表周期，窗口键保留上游额度桶和实际时长；周期分类供展示及智能调度使用
        let key = match window_seconds {
            Some(seconds) => format!("{source}:{seconds}s"),
            None => format!("{source}:{name}"),
        };
        output.push(CodexQuotaWindow {
            key,
            source: source.to_owned(),
            account_wide,
            limit_name: limit_name.map(str::to_owned),
            kind,
            role,
            window_seconds,
            used_percent,
            reset_at,
            limit_reached,
        });
    }
    // 同桶同周期无法仅凭时长区分，保留官方槽位，避免合并两个独立限制
    if let [primary, secondary] = &mut output[start..]
        && primary.key == secondary.key
    {
        primary.key.push_str(":primary_window");
        secondary.key.push_str(":secondary_window");
    }
    Ok(())
}

fn optional_positive_u64(
    object: &Map<String, Value>,
    key: &str,
) -> Result<Option<u64>, CodexCredentialQuotaError> {
    object
        .get(key)
        .map(|value| {
            value
                .as_u64()
                .filter(|value| *value > 0)
                .ok_or(CodexCredentialQuotaError::InvalidCredentialData)
        })
        .transpose()
}

const fn quota_window_kind(seconds: Option<u64>) -> CodexQuotaWindowKind {
    match seconds {
        Some(value) if value >= 17_100 && value <= 18_900 => CodexQuotaWindowKind::ShortTerm,
        Some(value) if value >= 574_560 && value <= 635_040 => CodexQuotaWindowKind::Weekly,
        Some(value) if value >= 2_462_400 && value <= 2_721_600 => CodexQuotaWindowKind::Monthly,
        _ => CodexQuotaWindowKind::Other,
    }
}

#[derive(Default)]
struct QuotaAggregate {
    recognized: bool,
    remaining_percent: Option<u8>,
    resets_at: Option<DateTime<Utc>>,
}

impl QuotaAggregate {
    fn observe_rate_limit(&mut self, value: &Value) -> Result<(), CodexCredentialQuotaError> {
        let object = value
            .as_object()
            .ok_or(CodexCredentialQuotaError::InvalidCredentialData)?;
        self.recognized = true;
        let _ = optional_bool(object, "limit_reached")?;
        let _ = optional_bool(object, "allowed")?;
        for key in ["primary_window", "secondary_window"] {
            if let Some(window) = object.get(key) {
                self.observe_window(window)?;
            }
        }
        Ok(())
    }

    fn observe_window(&mut self, value: &Value) -> Result<(), CodexCredentialQuotaError> {
        if value.is_null() {
            return Ok(());
        }
        let object = value
            .as_object()
            .ok_or(CodexCredentialQuotaError::InvalidCredentialData)?;
        if let Some(used) = object.get("used_percent") {
            let used = used
                .as_f64()
                .filter(|value| value.is_finite() && *value >= 0.0)
                .ok_or(CodexCredentialQuotaError::InvalidCredentialData)?;
            let remaining = (100.0 - used).clamp(0.0, 100.0).round() as u8;
            self.remaining_percent = Some(
                self.remaining_percent
                    .map_or(remaining, |current| current.min(remaining)),
            );
        }
        if let Some(reset) = object.get("reset_at") {
            let seconds = reset
                .as_i64()
                .filter(|seconds| *seconds > 0)
                .ok_or(CodexCredentialQuotaError::InvalidCredentialData)?;
            let reset = DateTime::<Utc>::from_timestamp(seconds, 0)
                .ok_or(CodexCredentialQuotaError::InvalidCredentialData)?;
            self.resets_at = Some(self.resets_at.map_or(reset, |current| current.min(reset)));
        }
        Ok(())
    }

    fn observe_metadata_object(
        &mut self,
        value: &Value,
        key: &str,
    ) -> Result<(), CodexCredentialQuotaError> {
        if value.is_null() {
            return Ok(());
        }
        let object = value
            .as_object()
            .ok_or(CodexCredentialQuotaError::InvalidCredentialData)?;
        self.recognized = true;
        let _ = optional_bool(object, key)?;
        Ok(())
    }
}

fn optional_bool(
    object: &Map<String, Value>,
    key: &str,
) -> Result<Option<bool>, CodexCredentialQuotaError> {
    object
        .get(key)
        .map(|value| {
            value
                .as_bool()
                .ok_or(CodexCredentialQuotaError::InvalidCredentialData)
        })
        .transpose()
}
