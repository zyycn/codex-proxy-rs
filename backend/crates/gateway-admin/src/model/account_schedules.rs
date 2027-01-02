//! 账号排班的轻量目录与批量变更合同

use super::{AdminError, problem::AccountError};
use chrono::{DateTime, Offset, TimeDelta, Utc};
use gateway_core::account::duty::{DailyShift, SchedulePolicy};
use gateway_core::time::DeploymentTimeZone;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleAccount {
    pub id: String,
    pub name: String,
    #[serde(skip)]
    pub provider_kind: String,
    #[serde(skip)]
    pub has_cached_quota: bool,
    pub authentication_kind: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub plan_type: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub plan_type_display: Option<String>,
    pub group_ids: Vec<String>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Serialize)]
pub struct ScheduleGroup {
    pub id: String,
    pub name: String,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ScheduleChange {
    #[serde(default)]
    pub clear: bool,
    #[cfg_attr(feature = "openapi", schema(minimum = 1))]
    pub revision: u64,
    pub policy: Option<SchedulePolicy>,
    pub targets: Vec<TargetChange>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum TargetKind {
    Account,
    Group,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TargetChange {
    pub kind: TargetKind,
    pub id: String,
    pub action: ScheduleAction,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ScheduleAction {
    Remove,
    Set(Vec<DailyShift>),
}

impl ScheduleChange {
    pub fn validate(&self) -> Result<(), AdminError> {
        if self.revision == 0
            || !self.clear && self.policy.is_none() && self.targets.is_empty()
            || self
                .policy
                .is_some_and(|p| !(1..=100).contains(&p.limit_percent))
        {
            return Err(AccountError::SchedulePolicyInvalid.into());
        }
        validate_targets(&self.targets)
    }
}

fn validate_targets(changes: &[TargetChange]) -> Result<(), AdminError> {
    let mut targets = BTreeSet::new();
    for target in changes {
        if !targets.insert((target.kind, &target.id)) || target.id.is_empty() {
            return Err(AccountError::ScheduleTargetInvalid.into());
        }
        if let ScheduleAction::Set(shifts) = &target.action {
            let mut ids = BTreeSet::new();
            let mut spans = Vec::new();
            for shift in shifts {
                if shift.start >= 1440
                    || shift.end >= 1440
                    || uuid::Uuid::parse_str(&shift.id).is_err()
                    || !ids.insert(&shift.id)
                {
                    return Err(AccountError::ShiftInvalid.into());
                }
                if shift.start < shift.end {
                    spans.push((shift.start, shift.end));
                } else {
                    spans.push((shift.start, 1440));
                    if shift.end > 0 {
                        spans.push((0, shift.end));
                    }
                }
            }
            spans.sort_unstable();
            if spans.windows(2).any(|w| w[0].1 > w[1].0) {
                return Err(AccountError::ShiftsOverlap.into());
            }
        }
    }
    Ok(())
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum ScheduleScope {
    Roster,
    Account,
    Group,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ScheduleQuery {
    pub scope: ScheduleScope,
    #[cfg_attr(feature = "openapi", schema(minimum = 1))]
    pub page: u32,
    #[cfg_attr(feature = "openapi", schema(minimum = 1, maximum = 100))]
    pub page_size: u32,
    pub revision: Option<u64>,
    #[serde(default)]
    pub search: String,
    #[serde(default)]
    pub group_id: String,
    #[serde(default)]
    pub targets: Vec<TargetChange>,
    #[serde(default)]
    pub clear: bool,
    #[cfg_attr(feature = "openapi", schema(maximum = 1439))]
    pub summary_minute: Option<u16>,
    #[serde(default)]
    pub include_summary: bool,
}

impl ScheduleQuery {
    pub fn validate(&self) -> Result<(), AdminError> {
        if self.page == 0
            || !(1..=100).contains(&self.page_size)
            || self.summary_minute.is_some_and(|minute| minute >= 1440)
        {
            return Err(AccountError::ScheduleQueryInvalid.into());
        }
        validate_targets(&self.targets)
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ScheduleItem {
    Account {
        #[serde(flatten)]
        account: ScheduleAccount,
        #[cfg_attr(feature = "openapi", schema(required = true))]
        shifts: Option<Vec<DailyShift>>,
    },
    Group {
        #[serde(flatten)]
        group: ScheduleGroup,
        #[cfg_attr(feature = "openapi", schema(required = true))]
        shifts: Option<Vec<DailyShift>>,
    },
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Serialize, Deserialize)]
pub struct ScheduleBand {
    pub start: u16,
    pub end: u16,
    pub count: u64,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleSummary {
    pub target_count: u64,
    pub pool_count: u64,
    pub available: u64,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub off_duty: Option<String>,
    pub visible: u64,
    pub current: u64,
    pub bands: Vec<ScheduleBand>,
    pub editing: ScheduleEditingBasis,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleEditingBasis {
    pub bands: Vec<ScheduleBand>,
    pub available: u64,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub off_duty: Option<String>,
    pub cohorts: Vec<ScheduleCohort>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Serialize, Deserialize)]
pub struct ScheduleCohort {
    pub targets: Vec<String>,
    pub fixed: Vec<(u16, u16)>,
    pub count: u64,
    pub example: String,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Serialize)]
pub struct ScheduleList {
    pub revision: u64,
    pub policy: SchedulePolicy,
    pub items: Vec<ScheduleItem>,
    pub total: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(nullable = false))]
    pub groups: Option<Vec<ScheduleGroup>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(nullable = false))]
    pub summary: Option<ScheduleSummary>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Serialize)]
pub struct ScheduleQueryResult {
    #[serde(flatten)]
    pub page: ScheduleList,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(nullable = false))]
    pub clock: Option<ScheduleClock>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleClock {
    pub valid_for_millis: i64,
    pub unix_millis: i64,
    pub minute: u16,
}

impl ScheduleClock {
    #[must_use]
    pub fn at(now: DateTime<Utc>, timezone: DeploymentTimeZone) -> Self {
        let offset = |minutes| {
            timezone
                .local(now + TimeDelta::minutes(minutes))
                .offset()
                .fix()
        };
        let current = offset(0);
        let mut end = 24 * 60;
        // 同一偏移下可用经过的分钟推进本地时钟；遇到夏令时跳变就在边界重新采样
        if offset(end) != current {
            let mut start = 0;
            while end - start > 1 {
                let mid = (start + end) / 2;
                if offset(mid) == current {
                    start = mid;
                } else {
                    end = mid;
                }
            }
        }
        let unix_millis = now.timestamp_millis();
        Self {
            valid_for_millis: end * 60_000 - unix_millis.rem_euclid(60_000),
            unix_millis,
            minute: timezone.minute_of_day(now),
        }
    }
}
