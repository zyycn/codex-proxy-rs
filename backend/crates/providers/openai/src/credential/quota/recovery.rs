//! 将耗尽窗口的恢复基准与最新用量分开持久化，允许各窗口分批恢复

use std::collections::{BTreeMap, BTreeSet};
use std::time::SystemTime;

use chrono::{DateTime, Utc};
use gateway_core::account::{ProviderAccount, QuotaAccessState, QuotaEvidence, QuotaState};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::super::types::known_plan_name;
use super::{
    CodexAccountQuotaSnapshot, CodexCredentialQuotaError, CodexQuotaWindow, CodexQuotaWindowKind,
    document::plan_changed,
};

pub(super) const RECOVERY_FIELD: &str = "_quota_recovery";
const RESET_RECOVERY_MAX_USED_PERCENT: f64 = 10.0;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct QuotaRecovery {
    // 绑定本次耗尽事实，避免真实推理成功后再次耗尽时复用上次的恢复进度
    exhausted_at_micros: i64,
    // 套餐可能先于用量更新，后续复查仍需与本次耗尽时的套餐比较
    #[serde(default, skip_serializing_if = "Option::is_none")]
    exhausted_plan: Option<String>,
    pending: BTreeMap<String, Option<DateTime<Utc>>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unmatched: Option<UnmatchedQuotaReset>,
    // 上次刷新已观察到未触顶的窗口，下一次仍有证据时解除
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    candidates: BTreeMap<String, ()>,
}

// 拒绝给出了复查时间，但快照无法将它归属到具体窗口
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct UnmatchedQuotaReset {
    reset_at: DateTime<Utc>,
    window_keys: BTreeSet<String>,
}

impl UnmatchedQuotaReset {
    fn recovered(&self, refreshed: &CodexAccountQuotaSnapshot) -> bool {
        SystemTime::from(self.reset_at) <= refreshed.observed_at()
            && refreshed.confirms_available_quota()
            && self
                .window_keys
                .iter()
                .all(|key| refreshed.general_windows().any(|w| w.key() == key))
    }
}

impl QuotaRecovery {
    fn new(state: QuotaState, baseline: &CodexAccountQuotaSnapshot) -> Self {
        let mut pending = BTreeMap::new();
        for window in baseline.general_windows() {
            if window.limit_reached() {
                pending.insert(window.key().to_owned(), window.reset_at());
            }
        }
        // 旧版从 primary 派生的账号 reset 不能覆盖明确的周窗口耗尽事实
        // 真实 usage_limit_reached 错误则可以补充尚未反映到百分比的耗尽窗口
        let error_deadline = state
            .reset_at()
            .filter(|at| {
                state.evidence() == Some(QuotaEvidence::UsageLimitReached)
                    && state.observed_at().is_some_and(|denied| *at > denied)
            })
            .map(DateTime::<Utc>::from);
        let hinted = baseline.denied_window(state);
        // 错误时间与快照周期不一致时，不能用错误时间替代窗口基线并误判已滚动
        let conflicting_reset = hinted
            .and_then(CodexQuotaWindow::reset_at)
            .zip(error_deadline)
            .is_some_and(|(window, error)| (window.timestamp() - error.timestamp()).abs() > 1);
        if let Some(window) = hinted {
            if !conflicting_reset {
                pending.insert(
                    window.key().to_owned(),
                    window.reset_at().or(error_deadline),
                );
            }
        } else if pending.is_empty() || state.evidence() == Some(QuotaEvidence::UsageLimitReached) {
            for window in baseline.general_windows() {
                // 错误与 usage 的秒级 reset 可能相差一秒；只用它识别窗口，
                // 后续推进比较始终使用该窗口自己的 reset
                let matches_error_reset = window.reset_at().zip(state.reset_at()).is_some_and(
                    |(window_reset, error_reset)| {
                        (window_reset.timestamp() - DateTime::<Utc>::from(error_reset).timestamp())
                            .abs()
                            <= 1
                    },
                );
                if matches_error_reset {
                    pending.insert(window.key().to_owned(), window.reset_at());
                }
            }
        }
        let unmatched = error_deadline
            .filter(|_| pending.is_empty() || conflicting_reset)
            .map(|reset_at| UnmatchedQuotaReset {
                reset_at,
                window_keys: baseline
                    .general_windows()
                    .map(|w| w.key().to_owned())
                    .collect(),
            });
        // 缺少可信的错误边界时保留原有的逐窗口复核
        if pending.is_empty() && unmatched.is_none() {
            pending.extend(
                baseline
                    .general_windows()
                    .map(|w| (w.key().to_owned(), w.reset_at())),
            );
        }
        Self {
            exhausted_at_micros: exhaustion_time(state),
            exhausted_plan: None,
            pending,
            unmatched,
            candidates: BTreeMap::new(),
        }
    }

    fn resume(
        account: &ProviderAccount,
        previous: Option<&CodexAccountQuotaSnapshot>,
        refreshed: &CodexAccountQuotaSnapshot,
    ) -> Self {
        let state = account.quota();
        let mut recovery = previous
            .and_then(|snapshot| snapshot.recovery_for(state))
            .cloned()
            .unwrap_or_else(|| Self::new(state, previous.unwrap_or(refreshed)));
        if recovery.pending.is_empty() && recovery.unmatched.is_none() {
            recovery = Self {
                exhausted_plan: recovery.exhausted_plan,
                ..Self::new(state, refreshed)
            };
        }
        if recovery.exhausted_plan.is_none() {
            recovery.exhausted_plan = previous
                .and_then(CodexAccountQuotaSnapshot::plan_type)
                .or(account.plan_type())
                .and_then(known_plan_name)
                .map(str::to_owned);
        }
        recovery
    }

    // 已确认窗口全部到期后，明确放行可以覆盖滞后的百分比
    fn pending_resets_confirmed(
        &self,
        refreshed: &CodexAccountQuotaSnapshot,
        has_window_hint: bool,
    ) -> bool {
        !self.pending.is_empty()
            && refreshed.quota().access() == QuotaAccessState::Allowed
            && self.pending.iter().all(|(key, reset)| {
                let reported = !has_window_hint
                    || refreshed
                        .general_windows()
                        .any(|w| w.key() == key && w.used_percent().is_some());
                reported
                    && reset.is_some_and(|reset| {
                        reset.timestamp_micros() > self.exhausted_at_micros
                            && SystemTime::from(reset) <= refreshed.observed_at()
                    })
            })
    }

    fn observe(&mut self, refreshed: &CodexAccountQuotaSnapshot, has_window_hint: bool) -> bool {
        let access = refreshed.quota().access();
        // 拒绝仍有效时，即便被点名的窗口已滚动，也要等待账号放行
        if has_window_hint && access != QuotaAccessState::Allowed {
            self.candidates.clear();
            for window in refreshed.general_windows().filter(|w| w.limit_reached()) {
                self.pending
                    .entry(window.key().to_owned())
                    .or_insert(window.reset_at());
            }
            return false;
        }
        let had_baseline = self.unmatched.is_some() || !self.pending.is_empty();
        self.unmatched.take_if(|reset| reset.recovered(refreshed));
        if self.pending_resets_confirmed(refreshed, has_window_hint) {
            self.pending.clear();
            self.candidates.clear();
            return self.unmatched.is_none();
        }
        let mut candidates = BTreeMap::new();
        for window in refreshed.general_windows() {
            let key = window.key();
            if let Some(previous_reset) = self.pending.get(key).copied() {
                let Some(previous_reset) = previous_reset else {
                    // 首次观测到该窗口只锚定 reset 基线，不构成解除证据
                    if !has_window_hint || window.used_percent().is_some() {
                        self.pending.insert(key.to_owned(), window.reset_at());
                    }
                    continue;
                };
                let Some(used) = window.used_percent() else {
                    continue;
                };
                if window.limit_reached() {
                    continue;
                }
                let advanced = window.reset_at().is_some_and(|at| at > previous_reset);
                if advanced && used < RESET_RECOVERY_MAX_USED_PERCENT {
                    self.pending.remove(key);
                    continue;
                }
                // 明确放行时，reset 的位移不影响连续两次未触顶的证据
                // 上游未给出放行状态时，只沿用同一窗口内用量回落的确认规则
                if access == QuotaAccessState::Allowed
                    || (access == QuotaAccessState::Unknown && !advanced)
                {
                    if self.candidates.contains_key(key) {
                        self.pending.remove(key);
                    } else {
                        candidates.insert(key.to_owned(), ());
                    }
                }
            } else if window.limit_reached() {
                self.pending.insert(key.to_owned(), window.reset_at());
            }
        }
        self.candidates = candidates;
        had_baseline && self.pending.is_empty() && self.unmatched.is_none()
    }
}

pub(super) fn exhaustion_time(state: QuotaState) -> i64 {
    DateTime::<Utc>::from(state.observed_at().unwrap_or(SystemTime::UNIX_EPOCH)).timestamp_micros()
}

impl CodexAccountQuotaSnapshot {
    // 旧版 /usage 把 allowed=false 与推理支出拒绝都记为 ProviderDenied
    // 只有拒绝、恢复进度和触顶窗口来自同一次观测，才能排除独立写入的支出拒绝
    pub(super) fn legacy_subscription_limit(&self) -> bool {
        let state = self.quota();
        state.evidence() == Some(QuotaEvidence::ProviderDenied)
            && state.observed_at() == Some(self.observed_at())
            && self.recovery_for(state).is_some()
            && self.general_windows().any(CodexQuotaWindow::limit_reached)
    }

    fn general_windows(&self) -> impl Iterator<Item = &CodexQuotaWindow> + Clone {
        self.windows().iter().filter(|w| w.is_account_wide())
    }

    fn confirms_available_quota(&self) -> bool {
        self.quota().access() == QuotaAccessState::Allowed
            && self.general_windows().next().is_some()
            && self
                .general_windows()
                .all(|w| w.used_percent().is_some() && !w.limit_reached())
    }

    fn recovery_for(&self, state: QuotaState) -> Option<&QuotaRecovery> {
        self.recovery
            .as_ref()
            .filter(|r| r.exhausted_at_micros == exhaustion_time(state))
    }

    // 周用量先回落时仍需完成该窗口的恢复确认，其他耗尽窗口不延长用卡复查
    pub(crate) fn weekly_recovery_pending(&self, state: QuotaState) -> bool {
        state.is_exhausted()
            && self.recovery_for(state).is_some_and(|recovery| {
                self.general_windows().any(|window| {
                    window.kind() == CodexQuotaWindowKind::Weekly
                        && recovery.pending.contains_key(window.key())
                })
            })
    }
}

/// 后台按最早窗口逐个复核，客户端需要等所有阻塞窗口都重置
/// 耗尽时间随持久化精确到微秒，同一凭据的新一次拒绝不能沿用旧提示
#[derive(Debug, Clone, Copy)]
pub(super) struct QuotaResetHint {
    exhausted_at_micros: i64,
    reset_at: Option<SystemTime>,
    pub(super) credit_probe_snapshot: Option<(SystemTime, QuotaEvidence)>,
}

impl QuotaResetHint {
    pub(super) fn from_snapshot(snapshot: &CodexAccountQuotaSnapshot) -> Option<Self> {
        let state = snapshot.quota();
        if !state.is_exhausted() {
            return None;
        }
        Some(Self {
            exhausted_at_micros: exhaustion_time(state),
            reset_at: Self::latest_reset(snapshot, state),
            credit_probe_snapshot: state
                .evidence()
                .filter(|_| snapshot.can_probe_credits())
                .map(|evidence| (snapshot.observed_at(), evidence)),
        })
    }

    fn latest_reset(snapshot: &CodexAccountQuotaSnapshot, state: QuotaState) -> Option<SystemTime> {
        let exhausted = snapshot.general_windows().filter(|w| w.limit_reached());
        // 仅有 allowed=false 时，后台可能用未触顶窗口安排复查，不能据此承诺恢复时间
        if state.evidence() != Some(QuotaEvidence::UsageLimitReached)
            && exhausted.clone().next().is_none()
        {
            return None;
        }
        if let Some(recovery) = snapshot.recovery_for(state) {
            let mut latest = recovery.unmatched.as_ref().map(|reset| reset.reset_at);
            for reset in recovery.pending.values() {
                latest = latest.max(Some((*reset)?));
            }
            return latest.map(SystemTime::from);
        }
        // 被动快照没有恢复记录，直接拒绝给出的时间或明确指出的窗口也可作为依据
        let mut latest = state.reset_at().or_else(|| {
            snapshot
                .denied_window(state)?
                .reset_at()
                .map(SystemTime::from)
        });
        for window in exhausted {
            latest = latest.max(Some(window.reset_at()?.into()));
        }
        latest
    }

    pub(super) fn for_state(&self, state: QuotaState) -> Option<SystemTime> {
        if self.exhausted_at_micros == exhaustion_time(state) {
            self.reset_at
        } else {
            state.reset_at()
        }
    }

    pub(super) fn probe_snapshot(&self, state: QuotaState) -> Option<SystemTime> {
        let (snapshot_at, evidence) = self.credit_probe_snapshot?;
        (self.exhausted_at_micros == exhaustion_time(state) && state.evidence() == Some(evidence))
            .then_some(snapshot_at)
    }
}

/// 统一手动刷新和 worker 的恢复规则
/// 已记录的耗尽窗口全部到期后，允许新的明确放行观察解除，兼容用量百分比滞后
pub(super) fn reconcile_refresh(
    account: &ProviderAccount,
    refreshed: &mut CodexAccountQuotaSnapshot,
    previous: Option<&CodexAccountQuotaSnapshot>,
    document: &mut Map<String, Value>,
) -> Result<QuotaState, CodexCredentialQuotaError> {
    document.remove(RECOVERY_FIELD);
    refreshed.recovery = None;
    let current = account.quota();
    // 点数已不再可用时，旧点数依据不能随下一次开关切换复活
    let mut state = if current.evidence() == Some(QuotaEvidence::CreditsAvailable) {
        QuotaState::exhausted(
            QuotaEvidence::AccountLimitReached,
            current.observed_at().unwrap_or(refreshed.observed_at()),
            current.reset_at(),
        )
        .merge_observation(refreshed.quota())
    } else if current.is_exhausted() {
        current
    } else {
        current.merge_observation(refreshed.quota())
    };
    if !state.is_exhausted() {
        return Ok(state);
    }
    let mut recovery = if current.is_exhausted() {
        QuotaRecovery::resume(account, previous, refreshed)
    } else {
        QuotaRecovery::new(state, refreshed)
    };
    let has_window_hint = state.limit_window_minutes().is_some();
    if let Some(old) = recovery.exhausted_plan.as_deref()
        && let Some(new) = refreshed.plan_type().and_then(known_plan_name)
        && plan_changed(old, new)
    {
        // 换套餐只改变提前恢复的条件，仍可按已确认的窗口到期恢复
        if refreshed.confirms_available_quota()
            || (recovery.unmatched.is_none()
                && recovery.pending_resets_confirmed(refreshed, has_window_hint))
        {
            return Ok(refreshed.quota());
        }
        recovery.candidates.clear();
        // 新套餐也已耗尽时，后续复核这次拒绝，不能再凭换套餐解除新限制
        if refreshed.quota().is_exhausted() {
            state = refreshed.quota();
            recovery = QuotaRecovery::new(state, refreshed);
        }
    } else if current.is_exhausted() && recovery.observe(refreshed, has_window_hint) {
        return Ok(QuotaState::allowed(refreshed.observed_at()));
    }
    if recovery.exhausted_plan.is_none() {
        recovery.exhausted_plan = refreshed
            .plan_type()
            .or(account.plan_type())
            .and_then(known_plan_name)
            .map(str::to_owned);
    }
    let reset_at = recovery
        .unmatched
        .as_ref()
        .map(|reset| reset.reset_at)
        .or_else(|| recovery.pending.values().filter_map(|reset| *reset).min())
        .map(SystemTime::from)
        .or(state.reset_at());
    // 复查确认套餐触顶后只校正来源，沿用原耗尽时间和领取进度
    let evidence = if refreshed.quota().evidence() == Some(QuotaEvidence::AccountLimitReached)
        && previous.is_some_and(|old| old.quota() == state && old.legacy_subscription_limit())
    {
        QuotaEvidence::AccountLimitReached
    } else {
        state
            .evidence()
            .unwrap_or(QuotaEvidence::AccountLimitReached)
    };
    let state = refreshed.access_with_credits(
        QuotaState::exhausted(
            evidence,
            state.observed_at().unwrap_or(refreshed.observed_at()),
            reset_at,
        )
        .with_limit_window_minutes(state.limit_window_minutes()),
        account.auto_use_quota_credits(),
    );
    if !state.is_exhausted() {
        return Ok(state);
    }
    document.insert(
        RECOVERY_FIELD.to_owned(),
        serde_json::to_value(&recovery)
            .map_err(|_| CodexCredentialQuotaError::InvalidCredentialData)?,
    );
    refreshed.recovery = Some(recovery);
    Ok(state)
}
