//! 查询不接受 Key、账号或 Provider 范围；禁止未知字段穿透权限边界

use chrono::Duration;
use gateway_admin::model::key_usage::{KeyUsageQuery, KeyUsageRecordKind, KeyUsageRecordsQuery};
use gateway_admin::model::problem::CommonError;
use gateway_admin::model::problem::InputError;
use serde::Deserialize;

use crate::admin::{AdminError, observability::UsageRecordKind};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct EmptyQuery {}

#[cfg_attr(feature = "openapi", derive(utoipa::IntoParams), into_params(parameter_in = Query))]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct OverviewQuery {
    period: Option<String>,
    as_of: Option<i64>,
    start_time: Option<String>,
    end_time: Option<String>,
    model: Option<String>,
}

impl OverviewQuery {
    pub(super) fn into_domain(
        self,
        timezone: gateway_core::time::DeploymentTimeZone,
    ) -> Result<KeyUsageQuery, AdminError> {
        let range = crate::time::query_range(
            self.start_time.as_deref(),
            self.end_time.as_deref(),
            self.period.as_deref(),
            self.as_of,
            timezone,
            "today",
        )
        .map_err(|_| CommonError::InvalidTimeRange)?;
        const MAX_DAYS: u16 = 31;
        if range.end - range.start > Duration::days(i64::from(MAX_DAYS)) {
            return Err(InputError::UsageRangeExceeded {
                limit: usize::from(MAX_DAYS),
            }
            .into());
        }
        let model = self
            .model
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        if model
            .as_ref()
            .is_some_and(|value| value.len() > 256 || value.chars().any(char::is_control))
        {
            return Err(AdminError::invalid_field("model"));
        }
        Ok(KeyUsageQuery { range, model })
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::IntoParams), into_params(parameter_in = Query))]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct RecordsQuery {
    period: Option<String>,
    as_of: Option<i64>,
    start_time: Option<String>,
    end_time: Option<String>,
    model: Option<String>,
    current_page: Option<u32>,
    page_size: Option<u16>,
    #[serde(default)]
    kind: UsageRecordKind,
}

impl RecordsQuery {
    pub(super) fn into_domain(
        self,
        timezone: gateway_core::time::DeploymentTimeZone,
    ) -> Result<KeyUsageRecordsQuery, AdminError> {
        let (current_page, page_size) = crate::validation::observability_pagination(
            self.current_page,
            self.page_size.unwrap_or(20),
        )?;
        Ok(KeyUsageRecordsQuery {
            usage: OverviewQuery {
                period: self.period,
                as_of: self.as_of,
                start_time: self.start_time,
                end_time: self.end_time,
                model: self.model,
            }
            .into_domain(timezone)?,
            kind: match self.kind {
                UsageRecordKind::Success => KeyUsageRecordKind::Success,
                UsageRecordKind::Error => KeyUsageRecordKind::Error,
                UsageRecordKind::All => KeyUsageRecordKind::All,
            },
            current_page,
            page_size,
        })
    }
}
