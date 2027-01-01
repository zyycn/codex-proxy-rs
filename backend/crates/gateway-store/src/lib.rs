//! 多 Provider 网关的 PostgreSQL 持久化与 Redis 协调 adapter
//!
//! 业务规则与 port 由 `gateway-core` / `gateway-admin` 拥有
//! 本 crate 只负责把 PostgreSQL 业务表
//! 和可丢失 Redis 状态映射为明确的基础设施操作

use std::fmt;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use gateway_admin::model::MutationContext;
use gateway_admin::model::auth::{AdminAuditEvent as AdminAuditModel, AuthSession, SessionSubject};
use gateway_admin::model::settings::{
    AdminApiKey, AdminApiKeyMutation, ModelMappings, ReplaceRuntimeSettings,
    RotationStrategy as AdminRotationStrategy, RuntimeSettings as AdminRuntimeSettings,
};
use gateway_admin::ports::backup::BackupStorePorts;
use gateway_admin::ports::store::{
    AdminAccountStorePorts, AdminStoreError, AdminStoreErrorKind, AdminStorePorts,
    AdminStoreResult, AuthStore, SettingsStore,
};
use gateway_core::CoreStorePorts;
use gateway_core::health::{HealthProbe, HealthState};
use gateway_core::provider_ports::ProviderStorePorts;
use gateway_core::task::{
    DaemonRestartPolicy, ScheduledTask, WorkerContribution, WorkerCycleContext, WorkerId,
    WorkerKind, WorkerLeaderLeasePort, WorkerLeaseRequest, WorkerRegistration, WorkerRunnable,
    WorkerSchedule, WorkerTaskError,
};
use serde::Deserialize;

mod admin_adapter;
mod bundle;
mod cluster;
mod config;
mod error;
mod lease_renewal;
mod timing;
mod value;
mod workers;

pub mod backup;
pub mod postgres;
pub mod redis;

pub(crate) use admin_adapter::*;
pub use bundle::*;
pub use cluster::{ClusterConfig, CoordinationStatus, RedisRecoveryError, cluster_id};
pub use config::*;
pub use error::{ConflictKind, StoreBackend, StoreError, StoreResult};
pub(crate) use error::{
    admin_store_error, core_store_error, postgres_unavailable, provider_unavailable,
    redis_unavailable,
};
pub(crate) use postgres::mutation_audit;
pub use value::*;
pub(crate) use workers::*;
pub use workers::{CommandStoreDrainError, PostgresHealthProbe, RequestAnalyticsCycle};
