//! 可丢失、可从 PostgreSQL 或 Provider 重建的 Redis 协调状态

use std::sync::Arc;

use sha2::{Digest, Sha256};

mod account_error_protection;
mod admin_account_runtime;
mod artifact_profile;
mod auth;
mod client_admission;
mod client_retry;
mod coordination_buffer;
mod credential_cooldown;
mod credential_leases;
mod credential_state;
mod lease_commands;
mod native_continuation;
mod oauth_pending;
mod provider_session_affinity;
mod provider_session_exclusion;
mod queues;
mod recent_requests;
mod runtime_change;
mod session_protection;
mod socket_directory;
mod wait_queue;
pub(crate) mod worker_lease;

pub use admin_account_runtime::*;
pub use artifact_profile::*;
pub use auth::*;
pub use client_admission::*;
pub use client_retry::*;
pub use coordination_buffer::*;
pub use credential_cooldown::*;
pub use credential_leases::*;
pub use credential_state::*;
pub use native_continuation::*;
pub use oauth_pending::*;
pub use provider_session_affinity::*;
pub use provider_session_exclusion::*;
pub use queues::RedisQueueStore;
pub use recent_requests::*;
pub use runtime_change::*;
pub use session_protection::*;
pub use socket_directory::RedisSocketDirectory;

use crate::{StoreError, StoreResult, require_nonempty};

/// 进程身份与启动时从 PostgreSQL 核实的协调代次一起装配，避免仅凭前缀加入另一部署
#[derive(Clone)]
pub struct RedisClusterInstance {
    id: Arc<str>,
    generation: Arc<str>,
}

impl RedisClusterInstance {
    pub fn new(id: &str, generation: &str) -> StoreResult<Self> {
        require_nonempty("cluster", "instance ID", id)?;
        require_nonempty("cluster", "coordination generation", generation)?;
        Ok(Self {
            id: id.into(),
            generation: generation.into(),
        })
    }
}

pub(crate) const MAX_REDIS_EXACT_INTEGER: u64 = (1_u64 << 53) - 1;

pub(crate) fn resource_fingerprint(entity: &'static str, value: &str) -> StoreResult<String> {
    require_nonempty(entity, "resource ID", value)?;
    Ok(hex::encode(Sha256::digest(value.as_bytes())))
}

fn scheduling_cursor_key(
    namespace: &str,
    client_key: &gateway_core::policy::ClientApiKeyId,
    provider: &gateway_core::routing::ProviderKind,
    suffix: &str,
) -> StoreResult<String> {
    let fingerprint = resource_fingerprint(
        "provider scheduling cursor",
        &format!("{}\0{}", client_key.as_str(), provider.as_str()),
    )?;
    Ok(format!(
        "{namespace}:scheduler:client-provider:{{{fingerprint}}}:{suffix}"
    ))
}

pub(crate) fn namespace(value: &str) -> StoreResult<String> {
    require_nonempty("Redis namespace", "namespace", value)?;
    if value.len() > 128
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        return Err(StoreError::InvalidData {
            source: None,
            entity: "Redis namespace",
            message: "namespace contains unsupported characters".to_owned(),
        });
    }
    Ok(value.to_owned())
}

/// 限制单批账号状态读取占用的 Redis 请求数，避免账号池规模直接变成并发峰值
pub(crate) const ACCOUNT_STATE_READ_CONCURRENCY: usize = 128;
