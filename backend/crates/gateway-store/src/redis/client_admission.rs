//! Client API Key 的 Redis RPM/并发原子准入与热状态恢复

use std::{borrow::Cow, collections::HashSet, sync::LazyLock, time::Duration};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use gateway_core::concurrency::{ConcurrencyWaitQueue, QueueClaim};
use gateway_core::engine::admission::{
    ClientAdmissionDecision as CoreAdmissionDecision, ClientAdmissionError as CoreAdmissionError,
    ClientAdmissionPort, ClientAdmissionRecovery as CoreAdmissionRecovery,
    ClientAdmissionRejection as CoreAdmissionRejection,
    ClientAdmissionRequest as CoreAdmissionRequest,
    ClientAdmissionRestoreResult as CoreAdmissionRestoreResult,
};
use gateway_core::policy::ClientApiKeyId;
use redis::{Script, aio::ConnectionManager};

use crate::{StoreError, StoreResult, redis_unavailable, require_nonempty};

use super::{
    MAX_REDIS_EXACT_INTEGER, RedisClusterInstance,
    lease_commands::{LeaseCommands, LeaseScripts},
    namespace, resource_fingerprint, wait_queue,
};

// 集群准入与单机恢复使用同一个 RPM 窗口
// 回收余量只影响 Redis 键的存活时间，不延长名额或计数的有效期
const ADMISSION_TIME: &str = r#"
local rpm_window_ms = 60 * 1000
local cleanup_grace_ms = 60 * 1000
local rpm_ttl_ms = rpm_window_ms + cleanup_grace_ms
local clock = redis.call('TIME')
local now_ms = tonumber(clock[1]) * 1000 + math.floor(tonumber(clock[2]) / 1000)
local function extend_ttl(key, ttl)
  local remaining = redis.call('PTTL', key)
  if remaining ~= -2 and remaining < ttl then redis.call('PEXPIRE', key, ttl) end
end
"#;

static LEASES: LazyLock<LeaseScripts> = LazyLock::new(|| {
    LeaseScripts::new(
        &[ADMISSION_TIME, ADMIT_SCRIPT].concat(),
        &[ADMISSION_TIME, RENEW_SCRIPT].concat(),
    )
});

// 只刷新既有并发成员，不写 RPM 窗口，也不复活已过期或已释放的租约
const RENEW_SCRIPT: &str = r#"
if not coordinated then return 0 end
local expires = tonumber(redis.call('ZSCORE', KEYS[1], ARGV[1]) or '0')
if expires <= now_ms then return 0 end
local ttl = tonumber(ARGV[2])
redis.call('ZADD', KEYS[1], 'XX', now_ms + ttl, ARGV[1])
extend_ttl(KEYS[1], ttl + cleanup_grace_ms)
return 1
"#;

const ADMIT_SCRIPT: &str = r#"
if not coordinated then return redis.error_reply('coordination state missing') end
if shared and not current(ARGV[8], ARGV[9], ARGV[3]) then return redis.error_reply('stale capacity revision') end
local cutoff = now_ms - rpm_window_ms
local lease_ttl_ms = tonumber(ARGV[2])
if now_ms + lease_ttl_ms > tonumber(ARGV[5]) then return 3 end
redis.call('ZREMRANGEBYSCORE', KEYS[1], '-inf', now_ms)
redis.call('ZREMRANGEBYSCORE', KEYS[2], '-inf', cutoff)

local rpm = tonumber(ARGV[4])
local remaining = rpm > 0 and rpm - redis.call('ZCARD', KEYS[2]) or math.huge
if remaining <= 0 then return 1 end
if tonumber(ARGV[6]) == 0 then return 2 end
local limit = tonumber(ARGV[3])
if limit > 0 then
  local free = math.min(remaining, limit - redis.call('ZCARD', KEYS[1]))
  if free <= 0 or (shared and not allowed(now_ms, free)) then return 2 end
end

local member = shared and (ARGV[7] .. ':' .. ARGV[1]) or ARGV[1]
if shared and (redis.call('ZSCORE', KEYS[1], member) or redis.call('ZSCORE', KEYS[2], ARGV[1])) then
  return 2
end
redis.call('ZADD', KEYS[1], now_ms + lease_ttl_ms, member)
redis.call('ZADD', KEYS[2], now_ms, ARGV[1])
if shared then leave() end

-- 已有的更长租约由 PTTL 保留，只需为本次新增成员延长有效期
extend_ttl(KEYS[1], math.max(rpm_ttl_ms, lease_ttl_ms + cleanup_grace_ms))
extend_ttl(KEYS[2], rpm_ttl_ms)
return 0
"#;

static RESTORE: LazyLock<Script> =
    LazyLock::new(|| Script::new(&[ADMISSION_TIME, RESTORE_SCRIPT].concat()));
const RESTORE_SCRIPT: &str = r#"
local cutoff = now_ms - rpm_window_ms
local recent_count = tonumber(ARGV[1])
local cursor = 2

for _ = 1, recent_count do
  local started_at_ms = tonumber(ARGV[cursor + 1])
  if started_at_ms > now_ms then return {-1, 0, 0} end
  cursor = cursor + 2
end

local running_count = tonumber(ARGV[cursor])
local running_cursor = cursor + 1

redis.call('ZREMRANGEBYSCORE', KEYS[1], '-inf', now_ms)
redis.call('ZREMRANGEBYSCORE', KEYS[2], '-inf', cutoff)

local restored_recent = 0
cursor = 2
for _ = 1, recent_count do
  local request_id = ARGV[cursor]
  local started_at_ms = tonumber(ARGV[cursor + 1])
  if started_at_ms > cutoff then
    local inserted = redis.call('ZADD', KEYS[2], 'NX', started_at_ms, request_id)
    if inserted == 1 then
      restored_recent = restored_recent + 1
    end
  end
  cursor = cursor + 2
end

local restored_running = 0
for _ = 1, running_count do
  local request_id = ARGV[running_cursor]
  local expires_at_ms = tonumber(ARGV[running_cursor + 1])
  if expires_at_ms > now_ms then
    restored_running = restored_running
      + redis.call('ZADD', KEYS[1], 'NX', expires_at_ms, request_id)
  end
  running_cursor = running_cursor + 2
end

local active_tail = redis.call('ZRANGE', KEYS[1], -1, -1, 'WITHSCORES')
local active_ttl = rpm_ttl_ms
if #active_tail == 2 then
  active_ttl = math.max(active_ttl, tonumber(active_tail[2]) - now_ms + cleanup_grace_ms)
end
extend_ttl(KEYS[1], active_ttl)
extend_ttl(KEYS[2], rpm_ttl_ms)
return {0, restored_recent, restored_running}
"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientAdmissionLimits {
    pub max_concurrency: u64,
    pub requests_per_minute: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientAdmissionRequest {
    pub model_request_id: String,
    pub client_api_key_ref: String,
    pub lease_ttl: Duration,
    pub allow_concurrency_acquire: bool,
    pub queue_claim: QueueClaim,
    pub limits: ClientAdmissionLimits,
}

impl ClientAdmissionRequest {
    pub fn validate(&self) -> StoreResult<()> {
        require_nonempty(
            "client admission",
            "model_request_id",
            &self.model_request_id,
        )?;
        require_nonempty(
            "client admission",
            "client_api_key_ref",
            &self.client_api_key_ref,
        )?;
        if self.lease_ttl.is_zero() {
            return Err(invalid("lease TTL must be positive"));
        }
        redis_duration_millis(self.lease_ttl)?;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientAdmissionRecentRequest {
    pub model_request_id: String,
    pub started_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientAdmissionRunningRequest {
    pub model_request_id: String,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientAdmissionRestore {
    pub client_api_key_ref: String,
    pub recent_requests: Vec<ClientAdmissionRecentRequest>,
    pub running_requests: Vec<ClientAdmissionRunningRequest>,
}

impl ClientAdmissionRestore {
    pub fn validate(&self) -> StoreResult<()> {
        require_nonempty(
            "client admission",
            "client_api_key_ref",
            &self.client_api_key_ref,
        )?;
        redis_len(self.recent_requests.len(), "recent request count")?;
        redis_len(self.running_requests.len(), "running request count")?;

        let mut recent_ids = HashSet::with_capacity(self.recent_requests.len());
        for request in &self.recent_requests {
            validate_recovery_request_id(&request.model_request_id)?;
            redis_timestamp_millis(request.started_at, "request start time")?;
            if !recent_ids.insert(request.model_request_id.as_str()) {
                return Err(invalid("recent request IDs must be unique"));
            }
        }

        let mut running_ids = HashSet::with_capacity(self.running_requests.len());
        for request in &self.running_requests {
            validate_recovery_request_id(&request.model_request_id)?;
            redis_timestamp_millis(request.expires_at, "request expiry time")?;
            if !running_ids.insert(request.model_request_id.as_str()) {
                return Err(invalid("running request IDs must be unique"));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientAdmissionRestoreResult {
    pub restored_recent_requests: u64,
    pub restored_running_requests: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientAdmissionRejection {
    RateLimited,
    ConcurrencyLimited,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientAdmissionDecision {
    Granted,
    Rejected(ClientAdmissionRejection),
}

#[async_trait]
pub trait ClientAdmissionRepository: Send + Sync {
    async fn admit_client_request(
        &self,
        request: &ClientAdmissionRequest,
    ) -> StoreResult<ClientAdmissionDecision>;
    async fn release_client_request(
        &self,
        client_api_key_ref: &str,
        model_request_id: &str,
    ) -> StoreResult<bool>;
    async fn restore_client_admission(
        &self,
        recovery: &ClientAdmissionRestore,
    ) -> StoreResult<ClientAdmissionRestoreResult>;
    async fn clear_client_admission(&self, client_api_key_ref: &str) -> StoreResult<()>;
}

#[derive(Clone)]
pub struct RedisClientAdmissionRepository {
    connection: ConnectionManager,
    namespace: String,
    waiting: ConcurrencyWaitQueue<ClientApiKeyId>,
    leases: LeaseCommands,
}

impl RedisClientAdmissionRepository {
    pub fn new(connection: ConnectionManager, key_namespace: &str) -> StoreResult<Self> {
        Ok(Self {
            connection,
            namespace: namespace(key_namespace)?,
            waiting: ConcurrencyWaitQueue::default(),
            leases: LEASES.bind(None),
        })
    }

    #[must_use]
    pub fn with_cluster_instance(
        mut self,
        instance: Option<&RedisClusterInstance>,
        client: &redis::Client,
    ) -> Self {
        if let Some(binding) = instance {
            self.waiting = wait_queue::shared(
                client,
                &self.connection,
                &self.namespace,
                "client",
                binding,
                ClientApiKeyId::as_str,
            );
            self.leases = LEASES.bind(instance);
        }
        self
    }

    fn lease_id<'a>(&self, request: &'a str) -> Cow<'a, str> {
        match self.leases.instance_id() {
            Some(instance) => Cow::Owned(format!("{instance}:{request}")),
            None => Cow::Borrowed(request),
        }
    }

    fn keys(&self, client_api_key_ref: &str) -> StoreResult<[String; 2]> {
        let fingerprint = resource_fingerprint("client admission", client_api_key_ref)?;
        let tag = format!("{{{fingerprint}}}");
        Ok([
            format!("{}:client:{tag}:active", self.namespace),
            format!("{}:client:{tag}:requests", self.namespace),
        ])
    }
}

#[async_trait]
impl ClientAdmissionRepository for RedisClientAdmissionRepository {
    async fn admit_client_request(
        &self,
        request: &ClientAdmissionRequest,
    ) -> StoreResult<ClientAdmissionDecision> {
        request.validate()?;
        if !self.leases.owns(&request.queue_claim) {
            return Err(invalid("queue claim belongs to a different instance"));
        }
        let keys = self.keys(&request.client_api_key_ref)?;
        let lease_ttl_ms = u64::try_from(request.lease_ttl.as_millis())
            .map_err(|source| invalid("lease TTL is too large").with_source(source))?;
        let mut connection = self.connection.clone();
        let code = self
            .leases
            .acquire(
                &self.namespace,
                "client",
                Some(&request.queue_claim),
                &keys,
                (
                    &request.model_request_id,
                    lease_ttl_ms,
                    // ZCARD 的取值都能精确表示，超过 Lua 精确范围的限额始终大于实际计数
                    request.limits.max_concurrency,
                    request.limits.requests_per_minute,
                    MAX_REDIS_EXACT_INTEGER,
                    u8::from(request.allow_concurrency_acquire),
                    self.leases.instance_id(),
                ),
            )
            .invoke_async::<i64>(&mut connection)
            .await
            .map_err(|source| redis_unavailable("admit client request", source))?;
        match code {
            0 => Ok(ClientAdmissionDecision::Granted),
            1 => Ok(ClientAdmissionDecision::Rejected(
                ClientAdmissionRejection::RateLimited,
            )),
            2 => Ok(ClientAdmissionDecision::Rejected(
                ClientAdmissionRejection::ConcurrencyLimited,
            )),
            3 => Err(invalid("lease expiry is outside the supported range")),
            _ => Err(invalid("Redis returned an unknown admission decision")),
        }
    }

    async fn release_client_request(
        &self,
        client_api_key_ref: &str,
        model_request_id: &str,
    ) -> StoreResult<bool> {
        require_nonempty("client admission", "model_request_id", model_request_id)?;
        let keys = self.keys(client_api_key_ref)?;
        let mut connection = self.connection.clone();
        self.leases
            .release(
                &mut connection,
                &self.namespace,
                "client",
                &keys[0],
                &self.lease_id(model_request_id),
                None,
            )
            .await
            .map_err(|source| redis_unavailable("release client request", source))
    }

    async fn restore_client_admission(
        &self,
        recovery: &ClientAdmissionRestore,
    ) -> StoreResult<ClientAdmissionRestoreResult> {
        if self.leases.instance_id().is_some() {
            return Err(invalid("cluster admission requires isolated recovery"));
        }
        recovery.validate()?;
        let keys = self.keys(&recovery.client_api_key_ref)?;
        let mut invocation = RESTORE.prepare_invoke();
        invocation.key(&keys[0]).key(&keys[1]).arg(redis_len(
            recovery.recent_requests.len(),
            "recent request count",
        )?);
        for request in &recovery.recent_requests {
            invocation
                .arg(&request.model_request_id)
                .arg(redis_timestamp_millis(
                    request.started_at,
                    "request start time",
                )?);
        }
        invocation.arg(redis_len(
            recovery.running_requests.len(),
            "running request count",
        )?);
        for request in &recovery.running_requests {
            invocation
                .arg(&request.model_request_id)
                .arg(redis_timestamp_millis(
                    request.expires_at,
                    "request expiry time",
                )?);
        }

        let mut connection = self.connection.clone();
        let (code, restored_recent_requests, restored_running_requests) = invocation
            .invoke_async::<(i64, u64, u64)>(&mut connection)
            .await
            .map_err(|source| redis_unavailable("restore client admission", source))?;
        if code == -1 {
            return Err(invalid("request start time is after Redis server time"));
        }
        if code != 0 {
            return Err(invalid("Redis returned an unknown recovery decision"));
        }
        Ok(ClientAdmissionRestoreResult {
            restored_recent_requests,
            restored_running_requests,
        })
    }

    async fn clear_client_admission(&self, client_api_key_ref: &str) -> StoreResult<()> {
        if self.leases.instance_id().is_some() {
            return Err(invalid("cannot clear active cluster admission"));
        }
        let keys = self.keys(client_api_key_ref)?;
        let mut connection = self.connection.clone();
        redis::cmd("DEL")
            .arg(&keys)
            .query_async::<i64>(&mut connection)
            .await
            .map_err(|source| redis_unavailable("clear client admission", source))?;
        Ok(())
    }
}

impl ClientAdmissionPort for RedisClientAdmissionRepository {
    fn admission_wait_queue(&self) -> ConcurrencyWaitQueue<ClientApiKeyId> {
        self.waiting.clone()
    }

    fn maintain(
        &self,
        key: &ClientApiKeyId,
        request: &gateway_core::engine::ModelRequestId,
        deadline: gateway_core::lifecycle::Deadline,
        cancellation: gateway_core::lifecycle::CancellationToken,
    ) -> Box<dyn gateway_core::lifecycle::LeaseGuard> {
        let repository = self.clone();
        let key = key.as_str().to_owned();
        let member = self.lease_id(request.as_str()).into_owned();
        Box::new(crate::lease_renewal::LeaseRenewal::spawn(
            deadline,
            None,
            Some((
                cancellation,
                gateway_core::lifecycle::RequestLeaseKind::ClientAdmission,
            )),
            move |ttl| {
                let repository = repository.clone();
                let key = key.clone();
                let member = member.clone();
                Box::pin(async move {
                    let keys = repository.keys(&key)?;
                    let mut connection = repository.connection.clone();
                    let renewed = repository
                        .leases
                        .renew(
                            &repository.namespace,
                            &keys[0],
                            &member,
                            redis_duration_millis(ttl)?,
                        )
                        .invoke_async::<i64>(&mut connection)
                        .await
                        .map_err(|source| redis_unavailable("renew client request", source))?;
                    Ok(renewed == 1)
                })
            },
        ))
    }

    fn abandon(&self, key: &ClientApiKeyId, request: &gateway_core::engine::ModelRequestId) {
        let repository = self.clone();
        let key = key.clone();
        let request = request.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            drop(runtime.spawn(async move {
                if let Err(error) = repository.release(&key, &request).await {
                    tracing::warn!(%error, "已取消准入的租约释放失败，依赖 TTL 收敛");
                }
            }));
        }
    }

    fn admit(
        &self,
        request: CoreAdmissionRequest,
    ) -> futures::future::BoxFuture<'_, Result<CoreAdmissionDecision, CoreAdmissionError>> {
        Box::pin(async move {
            self.admit_client_request(&ClientAdmissionRequest {
                model_request_id: request.model_request_id.as_str().to_owned(),
                client_api_key_ref: request.client_api_key_id.as_str().to_owned(),
                lease_ttl: request.lease_ttl,
                allow_concurrency_acquire: request.allow_concurrency_acquire,
                queue_claim: request.queue_claim,
                limits: ClientAdmissionLimits {
                    max_concurrency: request.limits.max_concurrency,
                    requests_per_minute: request.limits.requests_per_minute,
                },
            })
            .await
            .map(|decision| match decision {
                ClientAdmissionDecision::Granted => CoreAdmissionDecision::Granted,
                ClientAdmissionDecision::Rejected(ClientAdmissionRejection::RateLimited) => {
                    CoreAdmissionDecision::Rejected(CoreAdmissionRejection::RateLimited)
                }
                ClientAdmissionDecision::Rejected(ClientAdmissionRejection::ConcurrencyLimited) => {
                    CoreAdmissionDecision::Rejected(CoreAdmissionRejection::ConcurrencyLimited)
                }
            })
            .map_err(|source| CoreAdmissionError(Some(source.into())))
        })
    }

    fn release<'a>(
        &'a self,
        client_api_key_id: &'a ClientApiKeyId,
        model_request_id: &'a gateway_core::engine::ModelRequestId,
    ) -> futures::future::BoxFuture<'a, Result<bool, CoreAdmissionError>> {
        Box::pin(async move {
            let removed = self
                .release_client_request(client_api_key_id.as_str(), model_request_id.as_str())
                .await
                .map_err(|source| CoreAdmissionError(Some(source.into())))?;
            if removed {
                self.waiting.notify_capacity_available(client_api_key_id);
            }
            Ok(removed)
        })
    }

    fn restore(
        &self,
        recovery: CoreAdmissionRecovery,
    ) -> futures::future::BoxFuture<'_, Result<CoreAdmissionRestoreResult, CoreAdmissionError>>
    {
        Box::pin(async move {
            self.restore_client_admission(&ClientAdmissionRestore {
                client_api_key_ref: recovery.client_api_key_id.as_str().to_owned(),
                recent_requests: recovery
                    .recent_requests
                    .into_iter()
                    .map(|request| ClientAdmissionRecentRequest {
                        model_request_id: request.model_request_id.as_str().to_owned(),
                        started_at: DateTime::<Utc>::from(request.started_at),
                    })
                    .collect(),
                running_requests: recovery
                    .running_requests
                    .into_iter()
                    .map(|request| ClientAdmissionRunningRequest {
                        model_request_id: request.model_request_id.as_str().to_owned(),
                        expires_at: DateTime::<Utc>::from(request.expires_at),
                    })
                    .collect(),
            })
            .await
            .map(|restored| CoreAdmissionRestoreResult {
                restored_recent_requests: restored.restored_recent_requests,
                restored_running_requests: restored.restored_running_requests,
            })
            .map_err(|source| CoreAdmissionError(Some(source.into())))
        })
    }
}

fn invalid(message: &str) -> StoreError {
    StoreError::InvalidData {
        source: None,
        entity: "client admission",
        message: message.to_owned(),
    }
}

fn validate_recovery_request_id(model_request_id: &str) -> StoreResult<()> {
    require_nonempty("client admission", "model_request_id", model_request_id)
}

fn redis_duration_millis(duration: Duration) -> StoreResult<u64> {
    let milliseconds = u64::try_from(duration.as_millis())
        .map_err(|source| invalid("lease TTL is too large").with_source(source))?;
    redis_integer(milliseconds, "lease TTL")
}

fn redis_timestamp_millis(timestamp: DateTime<Utc>, field: &str) -> StoreResult<u64> {
    let milliseconds = u64::try_from(timestamp.timestamp_millis())
        .map_err(|source| invalid(field).with_source(source))?;
    redis_integer(milliseconds, field)
}

fn redis_len(length: usize, field: &str) -> StoreResult<u64> {
    let value = u64::try_from(length).map_err(|source| invalid(field).with_source(source))?;
    redis_integer(value, field)
}

fn redis_integer(value: u64, field: &str) -> StoreResult<u64> {
    if value > MAX_REDIS_EXACT_INTEGER {
        return Err(invalid(&format!(
            "{field} is outside Redis' exact integer range"
        )));
    }
    Ok(value)
}
