//! 每日重复的账号班次与接单资格，共享请求冻结的配置快照

use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, time::SystemTime};

use super::{ProviderAccountId, scope::RuntimeAccount};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DailyShift {
    pub id: String,
    pub start: u16,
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OffShiftSession {
    Rebind,
    #[default]
    Keep,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SchedulePolicy {
    pub enabled: bool,
    pub off_shift_session: OffShiftSession,
    pub early_finish: bool,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ScheduleDuty {
    OnDuty,
    OffDuty,
    QuotaReached,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AccountSchedules {
    pub timezone: crate::time::DeploymentTimeZone,
    pub accounts: BTreeMap<String, Vec<DailyShift>>,
    pub groups: BTreeMap<String, Vec<DailyShift>>,
    pub policy: SchedulePolicy,
}

impl AccountSchedules {
    /// 没有任何班表的账号沿用默认调度；个人和所在组有任一有效时段即可在班
    pub fn duty(
        &self,
        id: &ProviderAccountId,
        account: &RuntimeAccount,
        now: SystemTime,
        weekly_used_percent: Option<u8>,
    ) -> Option<ScheduleDuty> {
        if !self.policy.enabled || (self.accounts.is_empty() && self.groups.is_empty()) {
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
            && weekly_used_percent.is_some_and(|used| used >= self.policy.limit_percent)
        {
            return Some(ScheduleDuty::QuotaReached);
        }
        Some(ScheduleDuty::OnDuty)
    }
}
