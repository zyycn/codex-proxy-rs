//! 每日重复的账号班次与接单资格，共享请求冻结的配置快照

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, time::SystemTime};

use crate::time::DeploymentTimeZone;

use super::{ProviderAccountId, scope::RuntimeAccount};

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DailyShift {
    pub id: String,
    #[cfg_attr(feature = "openapi", schema(maximum = 1439))]
    pub start: u16,
    #[cfg_attr(feature = "openapi", schema(maximum = 1439))]
    pub end: u16,
}

impl DailyShift {
    pub fn contains(&self, minute: u16) -> bool {
        if self.start < self.end {
            (self.start..self.end).contains(&minute)
        } else {
            minute >= self.start || minute < self.end
        }
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OffShiftSession {
    Rebind,
    #[default]
    Keep,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SchedulePolicy {
    pub enabled: bool,
    pub off_shift_session: OffShiftSession,
    pub early_finish: bool,
    #[cfg_attr(feature = "openapi", schema(minimum = 1, maximum = 100))]
    pub limit_percent: u8,
}

impl Default for SchedulePolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            off_shift_session: OffShiftSession::default(),
            early_finish: false,
            limit_percent: 80,
        }
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ScheduleDuty {
    OnDuty,
    OffDuty,
    QuotaReached,
}

/// 缓存与账号列表沿用同一观测，跨日后不必等下一次额度刷新才能上班
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShiftUsage {
    pub observed_at: DateTime<Utc>,
    pub used_percent: u8,
}

/// 每个账号级周窗口独立累计，随 Provider 额度文档原子保存
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct WeeklyQuotaProgress {
    observed_at: DateTime<Utc>,
    used_percent: f64,
    daily_percent: f64,
}

impl WeeklyQuotaProgress {
    /// 已保存的第一条读数只作起点，不能把之前几天的用量计入当日
    #[must_use]
    pub fn baseline(observed_at: DateTime<Utc>, used_percent: f64) -> Self {
        Self {
            observed_at,
            used_percent,
            daily_percent: 0.0,
        }
    }

    /// 跨日只清除昨天的消耗，保留最后读数，避免漏算今天第一笔
    #[must_use]
    pub fn observe(
        previous: Option<Self>,
        observed_at: DateTime<Utc>,
        used_percent: f64,
        window_start: Option<DateTime<Utc>>,
        timezone: DeploymentTimeZone,
    ) -> Self {
        let day = timezone.local(observed_at).date_naive();
        let same_day = |at| timezone.local(at).date_naive() == day;
        let start = window_start.filter(|start| *start <= observed_at);
        let daily_percent = match previous {
            // 中途接入时只有本日开启的窗口可以从零起算
            None if start.is_some_and(same_day) => used_percent,
            None => 0.0,
            Some(last) => {
                let spent = if same_day(last.observed_at) {
                    last.daily_percent
                } else {
                    0.0
                };
                // 新周期不抵扣今天已经消耗的旧周期额度
                let delta = if let Some(start) = start.filter(|at| *at > last.observed_at) {
                    if same_day(start) { used_percent } else { 0.0 }
                } else {
                    (used_percent - last.used_percent).max(0.0)
                };
                (spent + delta).min(100.0)
            }
        };
        Self {
            observed_at,
            used_percent,
            daily_percent,
        }
    }

    #[must_use]
    pub fn usage(self) -> ShiftUsage {
        ShiftUsage {
            observed_at: self.observed_at,
            // 两个小数相减可能略低于整数阈值，容差仅覆盖百分制读数的浮点误差
            used_percent: (self.daily_percent + 100.0 * f64::EPSILON).floor() as u8,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AccountSchedules {
    pub timezone: DeploymentTimeZone,
    pub accounts: BTreeMap<String, Vec<DailyShift>>,
    pub groups: BTreeMap<String, Vec<DailyShift>>,
    pub policy: SchedulePolicy,
}

impl AccountSchedules {
    pub(super) fn is_active(&self) -> bool {
        self.policy.enabled && (!self.accounts.is_empty() || !self.groups.is_empty())
    }

    /// 内置账号按个人与分组班次的并集判断，插件账号加入授权分组不加入内置排班
    pub fn duty(
        &self,
        id: &ProviderAccountId,
        account: &RuntimeAccount,
        now: SystemTime,
        shift_usage: Option<ShiftUsage>,
    ) -> Option<ScheduleDuty> {
        if !self.is_active() || account.provider_kind().is_plugin() {
            return None;
        }
        let mut sources = self
            .accounts
            .get(id.as_str())
            .into_iter()
            .chain(
                account
                    .group_ids()
                    .iter()
                    .filter_map(|id| self.groups.get(id.as_str())),
            )
            .peekable();
        sources.peek()?;
        let minute = self.timezone.minute_of_day(now.into());
        if !sources.any(|shifts| shifts.iter().any(|shift| shift.contains(minute))) {
            return Some(ScheduleDuty::OffDuty);
        }
        if self.policy.early_finish
            && shift_usage.is_some_and(|usage| {
                usage.used_percent >= self.policy.limit_percent
                    && self.timezone.local(usage.observed_at).date_naive()
                        == self.timezone.local(now.into()).date_naive()
            })
        {
            return Some(ScheduleDuty::QuotaReached);
        }
        Some(ScheduleDuty::OnDuty)
    }
}
