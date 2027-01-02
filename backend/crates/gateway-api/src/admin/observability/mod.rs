//! Dashboard、用量与诊断查询的 wire 映射和固定路由

use std::collections::BTreeMap;

use axum::{Router, extract::State, http::StatusCode, response::IntoResponse, routing::get};
use chrono::{DateTime, Utc};
use gateway_admin::model::observability::{
    self as domain, ObservabilityPageSize as DomainPageSize,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::presenter::{format_compact_number, format_decimal_currency, format_number};
use super::{AdminAuth, AdminError, AdminQuery, AdminResponse, WireValidationError};

mod export;
mod plugin_trace;
mod presenter;
mod query;
mod queues;
mod routes;
mod wire;

pub(crate) use presenter::*;
pub use query::*;
pub use routes::*;
pub use wire::*;

#[cfg(feature = "openapi")]
pub(crate) fn openapi() -> utoipa::openapi::OpenApi {
    #[derive(utoipa::OpenApi)]
    #[openapi(
        components(schemas(UsageRecordKind, UsagePerformanceMetricKind, UsageCostMetricKind)),
        paths(
            queues::read,
            routes::dashboard_summary,
            routes::dashboard_trend,
            routes::usage_records,
            routes::usage_record_detail,
            routes::usage_records_summary,
            routes::usage_insights_overview,
            routes::usage_health,
            routes::usage_performance,
            routes::usage_cost,
            routes::usage_insights_diagnostics,
            routes::ops_errors,
            export::download
        )
    )]
    struct Api;

    <Api as utoipa::OpenApi>::openapi()
}
