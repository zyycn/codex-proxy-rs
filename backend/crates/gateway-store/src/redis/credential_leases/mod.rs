//! Provider、账号与 OAuth refresh 的 Redis lease/fencing

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{
    LazyLock,
    atomic::{AtomicU64, Ordering},
};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use gateway_core::account::{AccountRuntimeSignals, ProviderAccountId};
use gateway_core::concurrency::{ConcurrencyWaitQueue, LocalCapacityNotifications, QueueClaim};
use gateway_core::lifecycle::REQUEST_LEASE_TTL;
use gateway_core::policy::ClientApiKeyId;
use gateway_core::provider_ports::{
    ProviderConcurrencyPool, ProviderLeaseAcquisition, ProviderLeasePort, ProviderLeaseRequest,
    ProviderRefreshCapacityRequest, ProviderSchedulingLeaseRequest, ProviderSchedulingState,
    ProviderStoreError, ProviderStoreErrorKind,
};
use gateway_core::routing::ProviderKind;
use redis::{Script, aio::ConnectionManager};
use uuid::Uuid;

use crate::{Revision, StoreError, StoreResult, redis_unavailable, require_nonempty};

use super::{
    MAX_REDIS_EXACT_INTEGER,
    lease_commands::{ADMISSION_TIME, LeaseCommands, LeaseScripts, RPM_REMAINING},
    namespace, resource_fingerprint, wait_queue,
};

mod cleanup;
mod details;

const SIGNAL_TTL_MILLIS: u64 = 24 * 60 * 60 * 1_000;
// 限制单次脚本处理的账号数，避免大池查询长时间占用 Redis
const RUNTIME_SIGNAL_BATCH_SIZE: usize = 128;
// 复用同一条多路连接，小池只发一次请求，大池限制同时在途的批次
const RUNTIME_SIGNAL_IN_FLIGHT: usize = 4;
const OAUTH_REFRESH_LEASE_TTL: Duration = Duration::from_secs(5 * 60);
const OAUTH_REFRESH_CAPACITY_RESOURCE: &str = "oauth-refresh-global";

static LEASES: LazyLock<LeaseScripts> = LazyLock::new(|| {
    LeaseScripts::new(
        &[ADMISSION_TIME, RPM_REMAINING, ACQUIRE_SCRIPT].concat(),
        RENEW_SCRIPT,
    )
});
const ACQUIRE_SCRIPT: &str = r#"
if not coordinated then return redis.error_reply('coordination state missing') end
if shared and not current(ARGV[8], ARGV[9], ARGV[4]) then return redis.error_reply('stale capacity revision') end
redis.call('ZREMRANGEBYSCORE', KEYS[1], '-inf', now_ms)

local in_flight = redis.call('ZCARD', KEYS[1])
local max_concurrent = tonumber(ARGV[4])
local retry_ms = 0

if max_concurrent > 0 and in_flight >= max_concurrent then
  local earliest = redis.call('ZRANGE', KEYS[1], 0, 0, 'WITHSCORES')
  if #earliest == 2 then
    retry_ms = math.max(retry_ms, math.ceil(tonumber(earliest[2]) - now_ms))
  end
end

-- 只有启用限额的账号才维护窗口，普通池和审批池按账号合计
local remaining = math.huge
local rpm = tonumber(ARGV[7])
if rpm > 0 then
  remaining = rpm_remaining(KEYS[5], rpm)
  if remaining <= 0 then
    -- 调低上限后，需等到窗口内的计数低于新上限
    local next_slot = redis.call('ZRANGE', KEYS[5], -remaining, -remaining, 'WITHSCORES')
    retry_ms = math.max(retry_ms, tonumber(next_slot[2]) + rpm_window_ms - now_ms)
  end
end
if retry_ms > 0 then
  return {0, '0', '0', tostring(math.max(1, retry_ms))}
end
if shared then
  local free = max_concurrent > 0 and max_concurrent - in_flight or math.huge
  if not allowed(now_ms, math.min(free, remaining)) then return {0, '0', '0', '0'} end
end

local fence = redis.call('INCR', KEYS[2])
if fence > 9007199254740991 then
  return redis.error_reply('credential lease fencing token exceeds exact Lua integer range')
end
local expires_at = now_ms + tonumber(ARGV[3])
if expires_at > 9007199254740991 then
  return redis.error_reply('credential lease expiry exceeds exact Lua integer range')
end
local member = ARGV[1] .. '|' .. ARGV[2] .. '|' .. tostring(fence)
redis.call('ZADD', KEYS[1], expires_at, member)

local active_ttl = redis.call('PTTL', KEYS[1])
if active_ttl < tonumber(ARGV[3]) then
  redis.call('PEXPIRE', KEYS[1], ARGV[3])
end
redis.call('SET', KEYS[3], tostring(now_ms), 'PX', ARGV[5])
local fence_ttl = redis.call('PTTL', KEYS[2])
if fence_ttl < tonumber(ARGV[5]) then
  redis.call('PEXPIRE', KEYS[2], ARGV[5])
end
if ARGV[6] ~= '' then
    redis.call('HSET', KEYS[4], 'facts', ARGV[6], 'acquired_at', tostring(now_ms))
    redis.call('PEXPIRE', KEYS[4], ARGV[3])
end
if rpm > 0 then
  redis.call('ZADD', KEYS[5], now_ms, ARGV[2])
  redis.call('PEXPIRE', KEYS[5], rpm_window_ms)
end
if shared then leave() end
return {1, tostring(fence), tostring(expires_at), '0'}
"#;

const RENEW_SCRIPT: &str = r#"
if not coordinated then return {0, '0'} end
local clock = redis.call('TIME')
local now_ms = (tonumber(clock[1]) * 1000) + math.floor(tonumber(clock[2]) / 1000)
redis.call('ZREMRANGEBYSCORE', KEYS[1], '-inf', now_ms)
if redis.call('ZSCORE', KEYS[1], ARGV[1]) == false then
  return {0, '0'}
end
local expires_at = now_ms + tonumber(ARGV[2])
if expires_at > 9007199254740991 then
  return redis.error_reply('credential lease expiry exceeds exact Lua integer range')
end
redis.call('ZADD', KEYS[1], expires_at, ARGV[1])
local active_ttl = redis.call('PTTL', KEYS[1])
if active_ttl < tonumber(ARGV[2]) then
  redis.call('PEXPIRE', KEYS[1], ARGV[2])
end
redis.call('PEXPIRE', KEYS[2], ARGV[2])
return {1, tostring(expires_at)}
"#;

static SIGNAL: LazyLock<Script> = LazyLock::new(|| Script::new(SIGNAL_SCRIPT));
const SIGNAL_SCRIPT: &str = r#"
local clock = redis.call('TIME')
local now_ms = (tonumber(clock[1]) * 1000) + math.floor(tonumber(clock[2]) / 1000)
-- 快照只计未到期的成员，申请和续期时清理，空闲池由键的 TTL 回收
local minimum = '(' .. now_ms
local active, started = {}, {}
for i = 1, #KEYS, 2 do
  active[#active + 1] = KEYS[i]
  started[#started + 1] = KEYS[i + 1]
end
local has_leases = #active == 1 or redis.call('EXISTS', unpack(active)) > 0
local times = redis.call('MGET', unpack(started))
local signals, missing = {}, {}
for i, key in ipairs(active) do
  local in_flight = has_leases and redis.call('ZCOUNT', key, minimum, '+inf') or 0
  if not times[i] then missing[#missing + 1] = started[i] end
  signals[i] = {in_flight, times[i]}
end
-- MGET 对类型不符的键也返回空，不能把损坏的调度信号视为从未使用
if #missing > 0 and redis.call('EXISTS', unpack(missing)) > 0 then
  return redis.error_reply('invalid last-started signal type')
end
return signals
"#;

static ADVANCE_SCHEDULING_CURSOR: LazyLock<Script> =
    LazyLock::new(|| Script::new(ADVANCE_SCHEDULING_CURSOR_SCRIPT));
const ADVANCE_SCHEDULING_CURSOR_SCRIPT: &str = r#"
local cursor = redis.call('INCR', KEYS[1])
if cursor > tonumber(ARGV[1]) then
  redis.call('SET', KEYS[1], '1', 'PX', ARGV[2])
  cursor = 1
else
  redis.call('PEXPIRE', KEYS[1], ARGV[2])
end
return tostring(cursor - 1)
"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialLeaseScope {
    ProviderAccount,
    ProviderAccountReserved,
    OAuthRefreshCapacity,
    OAuthRefresh,
    QuotaRefresh,
    ProviderTask,
}

impl CredentialLeaseScope {
    const fn as_str(self) -> &'static str {
        match self {
            Self::ProviderAccount => "account",
            Self::ProviderAccountReserved => "account-reserved",
            Self::OAuthRefreshCapacity => "refresh-capacity",
            Self::OAuthRefresh => "refresh",
            Self::QuotaRefresh => "quota-refresh",
            Self::ProviderTask => "task",
        }
    }

    // 刷新和后台任务也要核对协调代次，只有两类账号并发池需要排队
    const fn queue_scope(self) -> &'static str {
        match self {
            Self::ProviderAccount | Self::ProviderAccountReserved => self.as_str(),
            _ => "",
        }
    }

    const fn scheduling(pool: ProviderConcurrencyPool) -> Self {
        match pool {
            ProviderConcurrencyPool::Shared => Self::ProviderAccount,
            ProviderConcurrencyPool::Reserved => Self::ProviderAccountReserved,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialLeaseRequest {
    pub scope: CredentialLeaseScope,
    pub resource_id: String,
    pub owner_id: String,
    pub ttl: Duration,
}

impl CredentialLeaseRequest {
    pub fn validate(&self) -> StoreResult<()> {
        require_nonempty("credential lease", "resource_id", &self.resource_id)?;
        require_nonempty("credential lease", "owner_id", &self.owner_id)?;
        supported_duration(self.ttl, false, "lease TTL")?;
        Ok(())
    }
}

/// 对任意明确资源施加并发数约束的计数 lease
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialBoundedLeaseRequest {
    pub queue_claim: QueueClaim,
    pub scope: CredentialLeaseScope,
    pub resource_id: String,
    pub owner_id: String,
    pub max_concurrent: u32,
    pub rpm_limit: u32,
    pub ttl: Duration,
}

impl CredentialBoundedLeaseRequest {
    pub fn validate(&self) -> StoreResult<()> {
        require_nonempty("credential bounded lease", "resource_id", &self.resource_id)?;
        require_nonempty("credential bounded lease", "owner_id", &self.owner_id)?;
        if self.max_concurrent == 0 && self.scope != CredentialLeaseScope::ProviderAccount {
            return Err(invalid("max_concurrent must be positive"));
        }
        supported_duration(self.ttl, false, "lease TTL")?;
        Ok(())
    }

    fn lease_request(&self) -> CredentialLeaseRequest {
        CredentialLeaseRequest {
            scope: self.scope,
            resource_id: self.resource_id.clone(),
            owner_id: self.owner_id.clone(),
            ttl: self.ttl,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialLeaseGrant {
    pub lease_id: String,
    pub fencing_token: Revision,
    pub expires_at: DateTime<Utc>,
}

/// Redis 可丢失的账号调度信号
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialRuntimeSignal {
    pub resource_id: String,
    pub in_flight: u32,
    pub last_started_at: Option<DateTime<Utc>>,
}

pub enum CredentialBoundedLeaseAcquisition {
    Acquired(CredentialLeaseGuard),
    Busy { retry_after: Option<Duration> },
}

impl fmt::Debug for CredentialBoundedLeaseAcquisition {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Acquired(_) => formatter.write_str("Acquired([LEASE_GUARD])"),
            Self::Busy { retry_after } => formatter
                .debug_struct("Busy")
                .field("retry_after", retry_after)
                .finish(),
        }
    }
}

/// Drop 时在当前 Tokio runtime 上尽力释放；进程崩溃由 Redis TTL 回收
pub struct CredentialLeaseGuard {
    repository: RedisCredentialLeaseRepository,
    request: CredentialLeaseRequest,
    grant: Option<CredentialLeaseGrant>,
}

impl gateway_core::provider_ports::ProviderLeaseGuard for CredentialLeaseGuard {
    fn release(
        self: Box<Self>,
    ) -> futures::future::BoxFuture<'static, Result<(), ProviderStoreError>> {
        Box::pin(async move {
            (*self)
                .release()
                .await
                .map(|_| ())
                .map_err(|source| crate::provider_unavailable("release credential lease", source))
        })
    }
}

impl CredentialLeaseGuard {
    /// 自动续期仅属于返回 guard；丢失租约会取消依赖该槽位的请求
    pub fn maintain(
        self,
        deadline: gateway_core::lifecycle::Deadline,
        cancellation: gateway_core::lifecycle::CancellationToken,
    ) -> StoreResult<impl gateway_core::provider_ports::ProviderLeaseGuard> {
        Ok(RenewingSchedulingLease {
            _renewal: self.renewal(deadline, None, cancellation)?,
            _guard: self,
        })
    }

    fn renewal(
        &self,
        deadline: gateway_core::lifecycle::Deadline,
        initial_ttl: Option<Duration>,
        cancellation: gateway_core::lifecycle::CancellationToken,
    ) -> StoreResult<Option<crate::lease_renewal::LeaseRenewal>> {
        let repository = self.repository.clone();
        let lease_request = self.request.clone();
        let grant = self
            .grant
            .clone()
            .ok_or_else(|| crate::StoreError::InvalidData {
                source: None,
                entity: "credential lease",
                message: "lease has already been released".to_owned(),
            })?;
        Ok(crate::lease_renewal::LeaseRenewal::spawn(
            deadline,
            initial_ttl,
            Some((
                cancellation,
                gateway_core::lifecycle::RequestLeaseKind::Credential,
            )),
            move |ttl| {
                let repository = repository.clone();
                let mut lease_request = lease_request.clone();
                lease_request.ttl = ttl;
                let grant = grant.clone();
                Box::pin(async move {
                    repository
                        .renew_credential_lease(&lease_request, &grant)
                        .await
                        .map(|grant| grant.is_some())
                })
            },
        ))
    }

    #[must_use]
    pub fn grant(&self) -> Option<&CredentialLeaseGrant> {
        self.grant.as_ref()
    }

    pub async fn release(mut self) -> StoreResult<bool> {
        let Some(grant) = self.grant.take() else {
            return Ok(false);
        };
        self.repository
            .release_credential_lease(&self.request, &grant)
            .await
    }
}

struct RenewingSchedulingLease {
    // 先停止续期再释放 Redis 成员，防止释放与续期交错
    _renewal: Option<crate::lease_renewal::LeaseRenewal>,
    _guard: CredentialLeaseGuard,
}

impl gateway_core::provider_ports::ProviderLeaseGuard for RenewingSchedulingLease {
    fn release(
        self: Box<Self>,
    ) -> futures::future::BoxFuture<'static, Result<(), ProviderStoreError>> {
        let Self { _renewal, _guard } = *self;
        drop(_renewal);
        Box::new(_guard).release()
    }
}

impl fmt::Debug for CredentialLeaseGuard {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CredentialLeaseGuard")
            .field("scope", &self.request.scope)
            .field("resource_id", &"[FINGERPRINTED]")
            .field("owner_id", &"[FINGERPRINTED]")
            .field("grant", &self.grant)
            .finish()
    }
}

impl Drop for CredentialLeaseGuard {
    fn drop(&mut self) {
        let Some(grant) = self.grant.take() else {
            return;
        };
        let repository = self.repository.clone();
        let request = self.request.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            drop(runtime.spawn(async move {
                let _ = repository.release_credential_lease(&request, &grant).await;
            }));
        }
    }
}

#[async_trait]
pub trait CredentialLeaseRepository: Send + Sync {
    async fn acquire_credential_lease(
        &self,
        request: &CredentialLeaseRequest,
    ) -> StoreResult<Option<CredentialLeaseGrant>>;
    async fn renew_credential_lease(
        &self,
        request: &CredentialLeaseRequest,
        grant: &CredentialLeaseGrant,
    ) -> StoreResult<Option<CredentialLeaseGrant>>;
    async fn release_credential_lease(
        &self,
        request: &CredentialLeaseRequest,
        grant: &CredentialLeaseGrant,
    ) -> StoreResult<bool>;
    /// 管理端容量与自适应并发观测只统计普通池，不把审批占用投影为普通并发压力
    async fn credential_runtime_signals(
        &self,
        resource_ids: &[String],
    ) -> StoreResult<Vec<CredentialRuntimeSignal>>;
    async fn try_acquire_bounded_lease(
        &self,
        request: &CredentialBoundedLeaseRequest,
    ) -> StoreResult<CredentialBoundedLeaseAcquisition>;
}

#[derive(Clone)]
pub struct RedisCredentialLeaseRepository {
    connection: ConnectionManager,
    namespace: String,
    leases: LeaseCommands,
    queues: std::sync::Arc<AccountQueues>,
}

enum AccountQueues {
    Local {
        ordinary: LocalCapacityNotifications<ProviderAccountId>,
        reserved: LocalCapacityNotifications<ProviderAccountId>,
    },
    Cluster {
        ordinary: ConcurrencyWaitQueue<ProviderAccountId>,
        reserved: ConcurrencyWaitQueue<ProviderAccountId>,
    },
}

impl RedisCredentialLeaseRepository {
    #[must_use]
    pub fn with_cluster_instance(
        mut self,
        instance: Option<&super::RedisClusterInstance>,
        client: &redis::Client,
    ) -> Self {
        let Some(instance) = instance else {
            return self;
        };
        let queue = |scope: CredentialLeaseScope| {
            wait_queue::shared(
                client,
                &self.connection,
                &self.namespace,
                scope.as_str(),
                instance,
                ProviderAccountId::as_str,
            )
        };
        self.leases = LEASES.bind(Some(instance));
        self.queues = std::sync::Arc::new(AccountQueues::Cluster {
            ordinary: queue(CredentialLeaseScope::ProviderAccount),
            reserved: queue(CredentialLeaseScope::ProviderAccountReserved),
        });
        self
    }

    #[must_use]
    pub fn wait_queue(
        &self,
        pool: ProviderConcurrencyPool,
    ) -> ConcurrencyWaitQueue<ProviderAccountId> {
        match self.queues.as_ref() {
            AccountQueues::Local { ordinary, reserved } => match pool {
                ProviderConcurrencyPool::Shared => ordinary.subscribe(),
                ProviderConcurrencyPool::Reserved => reserved.subscribe(),
            },
            AccountQueues::Cluster { ordinary, reserved } => match pool {
                ProviderConcurrencyPool::Shared => ordinary.clone(),
                ProviderConcurrencyPool::Reserved => reserved.clone(),
            },
        }
    }

    pub(super) async fn active_counts(
        &self,
        ids: &[ProviderAccountId],
        pool: ProviderConcurrencyPool,
    ) -> Option<Vec<usize>> {
        let scope = CredentialLeaseScope::scheduling(pool);
        super::wait_queue::live_counts(&self.connection, ids, |id| {
            self.active_key(scope, id.as_str())
                .map_err(|_| gateway_core::concurrency::QueueRejection::Unavailable)
        })
        .await
        .ok()
    }

    pub(super) async fn waiting_counts(
        &self,
        ids: &[ProviderAccountId],
        pool: ProviderConcurrencyPool,
    ) -> Option<Vec<usize>> {
        match self.queues.as_ref() {
            AccountQueues::Local { ordinary, reserved } => Some(match pool {
                ProviderConcurrencyPool::Shared => ordinary.depths(ids),
                ProviderConcurrencyPool::Reserved => reserved.depths(ids),
            }),
            AccountQueues::Cluster { ordinary, reserved } => match pool {
                ProviderConcurrencyPool::Shared => ordinary,
                ProviderConcurrencyPool::Reserved => reserved,
            }
            .depths(ids)
            .await
            .ok(),
        }
    }

    pub async fn try_acquire_bounded_lease_with_metadata(
        &self,
        request: &CredentialBoundedLeaseRequest,
        metadata: Option<&gateway_core::provider_ports::ProviderLeaseMetadata>,
    ) -> StoreResult<CredentialBoundedLeaseAcquisition> {
        self.acquire_bounded(request, metadata, None).await
    }

    async fn acquire_bounded(
        &self,
        request: &CredentialBoundedLeaseRequest,
        metadata: Option<&gateway_core::provider_ports::ProviderLeaseMetadata>,
        cleanup: Option<&cleanup::SchedulingLeaseCleanup>,
    ) -> StoreResult<CredentialBoundedLeaseAcquisition> {
        request.validate()?;
        if !self.leases.owns(&request.queue_claim) {
            return Err(invalid("queue claim belongs to a different instance"));
        }
        let lease_request = request.lease_request();
        let attempt = self
            .acquire_with_limits(
                &lease_request,
                request.max_concurrent,
                request.rpm_limit,
                metadata,
                cleanup,
                Some(&request.queue_claim),
            )
            .await?;
        match attempt.grant {
            Some(grant) => Ok(CredentialBoundedLeaseAcquisition::Acquired(
                CredentialLeaseGuard {
                    repository: self.clone(),
                    request: lease_request,
                    grant: Some(grant),
                },
            )),
            None => Ok(CredentialBoundedLeaseAcquisition::Busy {
                retry_after: attempt.retry_after,
            }),
        }
    }

    pub fn new(connection: ConnectionManager, key_namespace: &str) -> StoreResult<Self> {
        Ok(Self {
            connection,
            namespace: namespace(key_namespace)?,
            leases: LEASES.bind(None),
            queues: std::sync::Arc::new(AccountQueues::Local {
                ordinary: LocalCapacityNotifications::default(),
                reserved: LocalCapacityNotifications::default(),
            }),
        })
    }

    /// 获取带 Drop 释放语义的通用 lease guard，供 Provider refresh/task 组合器使用
    pub async fn try_acquire_guard(
        &self,
        request: CredentialLeaseRequest,
    ) -> StoreResult<Option<CredentialLeaseGuard>> {
        let grant = self.acquire_credential_lease(&request).await?;
        Ok(grant.map(|grant| CredentialLeaseGuard {
            repository: self.clone(),
            request,
            grant: Some(grant),
        }))
    }

    /// 原子推进跨进程共享、按 Client Key 与 Provider 隔离的调度游标
    pub async fn advance_scheduling_cursor(
        &self,
        client_api_key_id: &ClientApiKeyId,
        provider_kind: &ProviderKind,
    ) -> StoreResult<u64> {
        let key = super::scheduling_cursor_key(
            &self.namespace,
            client_api_key_id,
            provider_kind,
            "cursor",
        )?;
        let mut connection = self.connection.clone();
        let cursor = ADVANCE_SCHEDULING_CURSOR
            .key(key)
            .arg(MAX_REDIS_EXACT_INTEGER)
            .arg(SIGNAL_TTL_MILLIS)
            .invoke_async::<String>(&mut connection)
            .await
            .map_err(|source| redis_unavailable("advance provider scheduling cursor", source))?;
        cursor.parse::<u64>().map_err(|source| {
            invalid("Redis returned an invalid scheduling cursor").with_source(source)
        })
    }

    fn lease_key(&self, scope: CredentialLeaseScope, fingerprint: &str, suffix: &str) -> String {
        [
            self.namespace.as_str(),
            ":lease:",
            scope.as_str(),
            ":{",
            fingerprint,
            "}:",
            suffix,
        ]
        .concat()
    }

    fn signal_keys(&self, scope: CredentialLeaseScope, fingerprint: &str) -> [String; 2] {
        // 两个容量池独立计数，最近调度时间按账号共享，用于选号排序
        let signal_scope = if scope == CredentialLeaseScope::ProviderAccountReserved {
            CredentialLeaseScope::ProviderAccount
        } else {
            scope
        };
        [
            self.lease_key(scope, fingerprint, "active"),
            self.lease_key(signal_scope, fingerprint, "last-started"),
        ]
    }

    fn active_key(&self, scope: CredentialLeaseScope, resource_id: &str) -> StoreResult<String> {
        let fingerprint = resource_fingerprint("credential lease", resource_id)?;
        Ok(self.lease_key(scope, &fingerprint, "active"))
    }

    fn lease_member(
        request: &CredentialLeaseRequest,
        grant: &CredentialLeaseGrant,
    ) -> StoreResult<String> {
        let owner = resource_fingerprint("credential lease owner", &request.owner_id)?;
        Ok(format!(
            "{owner}|{}|{}",
            grant.lease_id,
            grant.fencing_token.get()
        ))
    }

    async fn acquire_with_limits(
        &self,
        request: &CredentialLeaseRequest,
        max_concurrent: u32,
        rpm_limit: u32,
        metadata: Option<&gateway_core::provider_ports::ProviderLeaseMetadata>,
        cleanup: Option<&cleanup::SchedulingLeaseCleanup>,
        claim: Option<&QueueClaim>,
    ) -> StoreResult<LeaseAttempt> {
        request.validate()?;
        if max_concurrent == 0 && request.scope != CredentialLeaseScope::ProviderAccount {
            return Err(invalid("max_concurrent must be positive"));
        }
        let fingerprint = resource_fingerprint("credential lease", &request.resource_id)?;
        let [active, started] = self.signal_keys(request.scope, &fingerprint);
        let fence = self.lease_key(request.scope, &fingerprint, "fence");
        let rpm_key = (rpm_limit > 0)
            .then(|| self.lease_key(CredentialLeaseScope::ProviderAccount, &fingerprint, "rpm"));
        let lease_id = Uuid::now_v7().to_string();
        let owner = resource_fingerprint("credential lease owner", &request.owner_id)?;
        let ttl_millis = duration_millis(request.ttl)?;
        let signal_ttl = SIGNAL_TTL_MILLIS.max(ttl_millis);
        let detail = details::encode(metadata)?;
        let command = self.leases.acquire(
            &self.namespace,
            request.scope.queue_scope(),
            claim,
            (
                &active,
                fence,
                started,
                details::detail_key(&active, &lease_id),
                rpm_key,
            ),
            (
                owner,
                &lease_id,
                ttl_millis,
                max_concurrent,
                signal_ttl,
                detail,
                rpm_limit,
            ),
        );
        let mut connection = self.connection.clone();
        let attempt = async move {
            let (acquired, fence, expires_at, retry_after): (i64, String, String, String) =
                crate::timing::observe(
                    "redis_account_acquire",
                    command.invoke_async(&mut connection),
                )
                .await
                .map_err(|source| redis_unavailable("acquire credential lease", source))?;
            if acquired == 0 {
                return Ok(LeaseAttempt {
                    grant: None,
                    retry_after: (retry_after != "0")
                        .then(|| duration(&retry_after))
                        .transpose()?,
                });
            }
            Ok(LeaseAttempt {
                grant: Some(grant(lease_id, &fence, &expires_at)?),
                retry_after: None,
            })
        };
        // 正常路径直接等 Redis 回包，仅等待中途被取消时才交给后台接续
        let mut pending = PendingAcquisition {
            repository: self,
            request,
            cleanup,
            attempt: Some(Box::pin(attempt)),
        };
        let result = pending.attempt.as_mut().expect("pending acquisition").await;
        pending.attempt = None;
        result
    }

    async fn runtime_signals(
        &self,
        resource_ids: &[impl AsRef<str> + Sync],
        pool: ProviderConcurrencyPool,
    ) -> StoreResult<Vec<CredentialRuntimeSignal>> {
        if resource_ids.is_empty() {
            return Ok(Vec::new());
        }
        for resource_id in resource_ids {
            require_nonempty(
                "credential runtime signal",
                "resource_id",
                resource_id.as_ref(),
            )?;
        }
        let scope = CredentialLeaseScope::scheduling(pool);
        if resource_ids.len() <= RUNTIME_SIGNAL_BATCH_SIZE {
            return self.load_signals(resource_ids, scope).await;
        }
        // 按输入顺序接收批次，保留调用方的重复账号，任一批次失败则整次读取失败
        let mut signals = Vec::with_capacity(resource_ids.len());
        for group in resource_ids.chunks(RUNTIME_SIGNAL_BATCH_SIZE * RUNTIME_SIGNAL_IN_FLIGHT) {
            let batches = group
                .chunks(RUNTIME_SIGNAL_BATCH_SIZE)
                .map(|ids| self.load_signals(ids, scope));
            for batch in futures::future::try_join_all(batches).await? {
                signals.extend(batch);
            }
        }
        Ok(signals)
    }

    async fn load_signals(
        &self,
        ids: &[impl AsRef<str> + Sync],
        scope: CredentialLeaseScope,
    ) -> StoreResult<Vec<CredentialRuntimeSignal>> {
        let mut connection = self.connection.clone();
        let mut invocation = SIGNAL.prepare_invoke();
        for id in ids {
            let fingerprint = resource_fingerprint("credential lease", id.as_ref())?;
            let [active, started] = self.signal_keys(scope, &fingerprint);
            invocation.key(active).key(started);
        }
        let rows: Vec<(i64, Option<String>)> = crate::timing::observe(
            "redis_account_signals",
            invocation.invoke_async(&mut connection),
        )
        .await
        .map_err(|source| redis_unavailable("load credential runtime signals", source))?;
        if rows.len() != ids.len() {
            return Err(invalid("Redis returned an invalid runtime signal count"));
        }
        let mut signals = Vec::with_capacity(ids.len());
        for (id, (in_flight, last_started)) in ids.iter().zip(rows) {
            let in_flight = u32::try_from(in_flight).map_err(|source| {
                invalid("Redis returned an invalid in-flight count").with_source(source)
            })?;
            let last_started_at = match last_started.as_deref() {
                None | Some("0") => None,
                Some(value) => Some(timestamp(value)?),
            };
            signals.push(CredentialRuntimeSignal {
                resource_id: id.as_ref().to_owned(),
                in_flight,
                last_started_at,
            });
        }
        Ok(signals)
    }
}

/// Store-owned 的通用 Provider lease 能力；具体 Provider 不感知 Redis
pub(crate) struct RedisProviderLeaseCoordinator {
    repository: RedisCredentialLeaseRepository,
    process_id: String,
    sequence: AtomicU64,
    cleanup: cleanup::SchedulingLeaseCleanup,
}

impl RedisProviderLeaseCoordinator {
    #[must_use]
    pub(crate) fn new(repository: RedisCredentialLeaseRepository) -> Self {
        let process_id = repository.leases.instance_id().map_or_else(
            || format!("gateway_{}", Uuid::now_v7().simple()),
            str::to_owned,
        );
        Self {
            repository,
            process_id,
            sequence: AtomicU64::new(0),
            cleanup: cleanup::SchedulingLeaseCleanup::default(),
        }
    }

    pub(crate) fn cleanup_worker(&self) -> impl gateway_core::task::DaemonTask + use<> {
        self.cleanup.clone()
    }

    fn owner_id(&self, operation: &str) -> String {
        let sequence = self.sequence.fetch_add(1, Ordering::Relaxed);
        format!("{}:{operation}:{sequence}", self.process_id)
    }

    async fn next_scheduling_cursor(
        &self,
        client_api_key_id: &ClientApiKeyId,
        provider_kind: &ProviderKind,
    ) -> Result<u64, ProviderStoreError> {
        self.repository
            .advance_scheduling_cursor(client_api_key_id, provider_kind)
            .await
            .map_err(|source| crate::provider_unavailable("advance scheduling cursor", source))
    }

    async fn load_signals(
        &self,
        accounts: &[ProviderAccountId],
        pool: ProviderConcurrencyPool,
    ) -> Result<BTreeMap<ProviderAccountId, AccountRuntimeSignals>, ProviderStoreError> {
        let ids = accounts
            .iter()
            .map(ProviderAccountId::as_str)
            .collect::<Vec<_>>();
        let signals = self
            .repository
            .runtime_signals(&ids, pool)
            .await
            .map_err(|source| crate::provider_unavailable("load scheduling signals", source))?;
        signals
            .into_iter()
            .map(|signal| {
                let account = ProviderAccountId::new(signal.resource_id).map_err(|_| {
                    ProviderStoreError::new(
                        ProviderStoreErrorKind::InvalidData,
                        "decode scheduling signals",
                    )
                })?;
                Ok((
                    account,
                    AccountRuntimeSignals {
                        in_flight: signal.in_flight,
                        recent_requests: 0,
                        last_started_at: signal.last_started_at.map(Into::into),
                        quota_reset_at: None,
                        shift_usage: None,
                        quota_reset_windows: None,
                        quota_remaining_rank: None,
                        cooldown: None,
                        failure_rate_basis_points: None,
                        first_output_latency_ms: None,
                    },
                ))
            })
            .collect()
    }

    async fn acquire_scheduling(
        &self,
        request: &ProviderSchedulingLeaseRequest,
    ) -> Result<ProviderLeaseAcquisition, ProviderStoreError> {
        let _acquisition = self.cleanup.acquire().await.ok_or_else(|| {
            ProviderStoreError::new(
                ProviderStoreErrorKind::Unavailable,
                "account lease coordinator is shutting down",
            )
        })?;
        let ttl = request.deadline().bounded(REQUEST_LEASE_TTL);
        if ttl.is_zero() {
            return Err(ProviderStoreError::new(
                ProviderStoreErrorKind::Unavailable,
                "acquire expired scheduling lease",
            ));
        }
        let acquire_started = std::time::Instant::now();
        let acquisition = self
            .repository
            .acquire_bounded(
                &CredentialBoundedLeaseRequest {
                    queue_claim: request.queue_claim().clone(),
                    scope: CredentialLeaseScope::scheduling(request.concurrency_pool()),
                    resource_id: request.account_id().as_str().to_owned(),
                    owner_id: self.owner_id("request"),
                    max_concurrent: request.max_concurrent().get(),
                    rpm_limit: request.rpm_limit(),
                    ttl,
                },
                request.metadata(),
                Some(&self.cleanup),
            )
            .await
            .map_err(|source| crate::provider_unavailable("acquire scheduling lease", source))?;
        Ok(match acquisition {
            CredentialBoundedLeaseAcquisition::Acquired(guard) => {
                let renewal = guard
                    .renewal(
                        request.deadline(),
                        Some(ttl.saturating_sub(acquire_started.elapsed())),
                        request.cancellation(),
                    )
                    .map_err(|source| {
                        crate::provider_unavailable("maintain scheduling lease", source)
                    })?;
                ProviderLeaseAcquisition::Acquired(Box::new(self.cleanup.track(
                    request.cancellation(),
                    async move {
                        drop(renewal);
                        guard.release().await
                    },
                )))
            }
            CredentialBoundedLeaseAcquisition::Busy { retry_after } => {
                ProviderLeaseAcquisition::Busy { retry_after }
            }
        })
    }

    async fn acquire_refresh_capacity(
        &self,
        request: ProviderRefreshCapacityRequest,
    ) -> Result<ProviderLeaseAcquisition, ProviderStoreError> {
        let acquisition = self
            .repository
            .try_acquire_bounded_lease(&CredentialBoundedLeaseRequest {
                queue_claim: QueueClaim::default(),
                scope: CredentialLeaseScope::OAuthRefreshCapacity,
                resource_id: OAUTH_REFRESH_CAPACITY_RESOURCE.to_owned(),
                owner_id: self.owner_id("refresh-capacity"),
                max_concurrent: request.max_concurrent().get(),
                rpm_limit: 0,
                ttl: OAUTH_REFRESH_LEASE_TTL,
            })
            .await
            .map_err(|source| crate::provider_unavailable("acquire refresh capacity", source))?;
        Ok(match acquisition {
            CredentialBoundedLeaseAcquisition::Acquired(guard) => {
                ProviderLeaseAcquisition::Acquired(Box::new(guard))
            }
            CredentialBoundedLeaseAcquisition::Busy { retry_after } => {
                ProviderLeaseAcquisition::Busy { retry_after }
            }
        })
    }
}

impl ProviderLeasePort for RedisProviderLeaseCoordinator {
    fn wait_queue(&self, pool: ProviderConcurrencyPool) -> ConcurrencyWaitQueue<ProviderAccountId> {
        self.repository.wait_queue(pool)
    }

    fn load_state<'a>(
        &'a self,
        client_api_key_id: &'a ClientApiKeyId,
        provider_kind: &'a ProviderKind,
        accounts: &'a [ProviderAccountId],
        pool: ProviderConcurrencyPool,
    ) -> futures::future::BoxFuture<'a, Result<ProviderSchedulingState, ProviderStoreError>> {
        Box::pin(async move {
            let signals = self.load_signals(accounts, pool).await?;
            let round_robin_cursor = self
                .next_scheduling_cursor(client_api_key_id, provider_kind)
                .await?;
            Ok(ProviderSchedulingState::new(signals, round_robin_cursor))
        })
    }

    fn try_acquire(
        &self,
        request: ProviderLeaseRequest,
    ) -> futures::future::BoxFuture<'_, Result<ProviderLeaseAcquisition, ProviderStoreError>> {
        Box::pin(async move {
            match request {
                ProviderLeaseRequest::Scheduling(request) => {
                    self.acquire_scheduling(&request).await
                }
                ProviderLeaseRequest::RefreshCapacity(request) => {
                    self.acquire_refresh_capacity(request).await
                }
                ProviderLeaseRequest::Refresh(request) => {
                    let lease = CredentialLeaseRequest {
                        scope: if request.is_quota() {
                            CredentialLeaseScope::QuotaRefresh
                        } else {
                            CredentialLeaseScope::OAuthRefresh
                        },
                        resource_id: request.account_id().as_str().to_owned(),
                        owner_id: self.owner_id("refresh"),
                        ttl: OAUTH_REFRESH_LEASE_TTL,
                    };
                    self.repository
                        .try_acquire_guard(lease)
                        .await
                        .map(|guard| match guard {
                            Some(guard) => ProviderLeaseAcquisition::Acquired(Box::new(guard)),
                            None => ProviderLeaseAcquisition::Busy { retry_after: None },
                        })
                        .map_err(|source| {
                            crate::provider_unavailable("acquire refresh lease", source)
                        })
                }
            }
        })
    }

    fn account_in_flight<'a>(
        &'a self,
        account_ids: &'a [ProviderAccountId],
    ) -> futures::future::BoxFuture<
        'a,
        Result<std::collections::BTreeMap<ProviderAccountId, u32>, ProviderStoreError>,
    > {
        Box::pin(async move {
            if account_ids.is_empty() {
                return Ok(std::collections::BTreeMap::new());
            }
            let ids = account_ids
                .iter()
                .map(ProviderAccountId::as_str)
                .collect::<Vec<_>>();
            let signals = self
                .repository
                .runtime_signals(&ids, ProviderConcurrencyPool::Shared)
                .await
                .map_err(|source| {
                    crate::provider_unavailable("load account in-flight signals", source)
                })?;
            Ok(signals
                .into_iter()
                .filter_map(|signal| {
                    let account_id = ProviderAccountId::new(signal.resource_id).ok()?;
                    Some((account_id, signal.in_flight))
                })
                .collect())
        })
    }
}

#[async_trait]
impl CredentialLeaseRepository for RedisCredentialLeaseRepository {
    async fn acquire_credential_lease(
        &self,
        request: &CredentialLeaseRequest,
    ) -> StoreResult<Option<CredentialLeaseGrant>> {
        self.acquire_with_limits(request, 1, 0, None, None, None)
            .await
            .map(|attempt| attempt.grant)
    }

    async fn renew_credential_lease(
        &self,
        request: &CredentialLeaseRequest,
        grant: &CredentialLeaseGrant,
    ) -> StoreResult<Option<CredentialLeaseGrant>> {
        request.validate()?;
        let active = self.active_key(request.scope, &request.resource_id)?;
        let member = Self::lease_member(request, grant)?;
        let mut connection = self.connection.clone();
        let (renewed, expires_at): (i64, String) = self
            .leases
            .renew(
                &self.namespace,
                (&active, details::detail_key(&active, &grant.lease_id)),
                &member,
                duration_millis(request.ttl)?,
            )
            .invoke_async(&mut connection)
            .await
            .map_err(|source| redis_unavailable("renew credential lease", source))?;
        if renewed == 0 {
            return Ok(None);
        }
        Ok(Some(CredentialLeaseGrant {
            lease_id: grant.lease_id.clone(),
            fencing_token: grant.fencing_token,
            expires_at: timestamp(&expires_at)?,
        }))
    }

    async fn release_credential_lease(
        &self,
        request: &CredentialLeaseRequest,
        grant: &CredentialLeaseGrant,
    ) -> StoreResult<bool> {
        request.validate()?;
        let active = self.active_key(request.scope, &request.resource_id)?;
        let member = Self::lease_member(request, grant)?;
        let mut connection = self.connection.clone();
        let released = self
            .leases
            .release(
                &mut connection,
                &self.namespace,
                request.scope.queue_scope(),
                &active,
                &member,
                Some(&details::detail_key(&active, &grant.lease_id)),
            )
            .await
            .map_err(|source| redis_unavailable("release credential lease", source))?;
        // 集群队首由 Redis 原子释放脚本通知，单机只在实际移除成员后唤醒
        if released && let AccountQueues::Local { ordinary, reserved } = self.queues.as_ref() {
            let notifications = match request.scope {
                CredentialLeaseScope::ProviderAccount => ordinary,
                CredentialLeaseScope::ProviderAccountReserved => reserved,
                _ => return Ok(released),
            };
            if let Ok(account) = ProviderAccountId::new(request.resource_id.clone()) {
                notifications.notify_capacity_available(&account);
            }
        }
        Ok(released)
    }

    async fn credential_runtime_signals(
        &self,
        resource_ids: &[String],
    ) -> StoreResult<Vec<CredentialRuntimeSignal>> {
        self.runtime_signals(resource_ids, ProviderConcurrencyPool::Shared)
            .await
    }

    async fn try_acquire_bounded_lease(
        &self,
        request: &CredentialBoundedLeaseRequest,
    ) -> StoreResult<CredentialBoundedLeaseAcquisition> {
        self.try_acquire_bounded_lease_with_metadata(request, None)
            .await
    }
}

struct LeaseAttempt {
    grant: Option<CredentialLeaseGrant>,
    retry_after: Option<Duration>,
}

struct PendingAcquisition<'a> {
    repository: &'a RedisCredentialLeaseRepository,
    request: &'a CredentialLeaseRequest,
    cleanup: Option<&'a cleanup::SchedulingLeaseCleanup>,
    attempt: Option<futures::future::BoxFuture<'static, StoreResult<LeaseAttempt>>>,
}

impl Drop for PendingAcquisition<'_> {
    fn drop(&mut self) {
        let Some(attempt) = self.attempt.take() else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let repository = self.repository.clone();
        let request = self.request.clone();
        let release = async move {
            // 仅凭申请时的账号不能安全释放，须取得本次脚本返回的租约和 fencing token
            if let Ok(LeaseAttempt {
                grant: Some(grant), ..
            }) = attempt.await
                && let Err(error) = repository.release_credential_lease(&request, &grant).await
            {
                tracing::warn!(%error, "已取消申请的租约释放失败，依赖 TTL 回收");
            }
        };
        if let Some(cleanup) = self.cleanup {
            cleanup.spawn(release);
        } else {
            drop(runtime.spawn(release));
        }
    }
}

fn grant(lease_id: String, fence: &str, expires_at: &str) -> StoreResult<CredentialLeaseGrant> {
    let fence = fence
        .parse::<u64>()
        .map_err(|source| invalid("Redis returned an invalid fencing token").with_source(source))?;
    Ok(CredentialLeaseGrant {
        lease_id,
        fencing_token: Revision::new(fence)?,
        expires_at: timestamp(expires_at)?,
    })
}

fn timestamp(value: &str) -> StoreResult<DateTime<Utc>> {
    let milliseconds = value
        .parse::<i64>()
        .map_err(|source| invalid("Redis returned an invalid timestamp").with_source(source))?;
    DateTime::from_timestamp_millis(milliseconds)
        .ok_or_else(|| invalid("Redis returned an out-of-range timestamp"))
}

fn duration(value: &str) -> StoreResult<Duration> {
    value
        .parse::<u64>()
        .map(Duration::from_millis)
        .map_err(|source| invalid("Redis returned an invalid retry interval").with_source(source))
}

fn supported_duration(value: Duration, allow_zero: bool, field: &'static str) -> StoreResult<()> {
    let milliseconds = value.as_millis();
    if (!allow_zero && milliseconds == 0) || milliseconds > u128::from(MAX_REDIS_EXACT_INTEGER) {
        return Err(invalid(&format!("{field} is outside the supported range")));
    }
    Ok(())
}

fn duration_millis(value: Duration) -> StoreResult<u64> {
    supported_duration(value, true, "duration")?;
    u64::try_from(value.as_millis())
        .map_err(|source| invalid("duration is too large").with_source(source))
}

fn invalid(message: &str) -> StoreError {
    StoreError::InvalidData {
        source: None,
        entity: "credential lease",
        message: message.to_owned(),
    }
}
