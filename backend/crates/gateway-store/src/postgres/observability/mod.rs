//! 从 `model_requests`、`ops_events` 与账号公共投影读取观测事实

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    str::FromStr,
};

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use gateway_admin::{
    model::{observability as admin_observability, usage_data::ProviderScope},
    ports::store::{AdminStoreResult, ObservabilityStore as AdminObservabilityStore},
};
use sqlx::{Connection, PgConnection, PgPool, Postgres, QueryBuilder, Row};

use crate::{
    DecimalAmount, StoreError, StoreResult, admin_store_error, postgres_unavailable,
    require_nonempty,
};

use super::usage_facts::{
    builtin_provider_predicate, completed_usage_in_scope, push_provider_scope,
};
use super::{
    completed_usage_fact_predicate, literal_contains_pattern, push_completed_usage_fact_filter,
    push_unrecovered_request_filter,
};

mod admin_adapter;
mod analytics;
mod mapping;
mod model;
mod queries;
mod query_budget;

pub use admin_adapter::*;
pub(crate) use analytics::accounts::{
    account_group_usage, account_usage_sort_values, account_usage_windows,
};
pub(crate) use analytics::backup_projection_ready;
pub(crate) use analytics::{AGGREGATE_COLLECTION, AnalyticsSnapshot};
pub use analytics::{AnalyticsMaintenance, AnalyticsStatus, PgRequestAnalyticsRepository};
pub(crate) use analytics::{begin_snapshot, declare_usage_statistics, decode_usage_statistics};
pub(crate) use mapping::*;
pub use model::*;
pub(crate) use queries::*;
pub use query_budget::*;
