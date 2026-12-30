//! 按 Key 或账号容量池裁决共享队位，唤醒只提示持有请求的实例重新选号

use std::{
    collections::HashMap,
    num::NonZeroU64,
    sync::{Arc, LazyLock, Mutex, OnceLock},
    time::Duration,
};

use futures::{StreamExt, future::BoxFuture};
use gateway_core::concurrency::{
    ConcurrencyWaitQueue, QueueRejection, SharedEnqueue, SharedPosition, SharedWaitQueue,
    SharedWaitTicket, WaitPriority,
};
use redis::{Script, ToRedisArgs, aio::ConnectionManager};
use tokio::sync::{Notify, oneshot};
use uuid::Uuid;

use super::{RedisClusterInstance, resource_fingerprint};

// 短时失联允许续位，最终期限始终受入队时的请求预算约束
const POSITION_TTL: Duration = Duration::from_secs(5);

// 协调代次与命名空间固定在参数末尾，续期只需检查这两项
pub(super) const COORDINATION: &str = r#"
local shared = true
local generation, ns = ARGV[#ARGV-1], ARGV[#ARGV]
local coordinated = redis.call('GET', ns .. ':coordination:v1') == generation
"#;

// KEYS[1] 与准入脚本共用 active 键，排序和存活期限分开，续约不改变 FIFO 位置
const QUEUE: &str = r#"
local scope, ticket, high = ARGV[#ARGV-4], ARGV[#ARGV-3], ARGV[#ARGV-2]
local order = KEYS[1] .. ':wait'
local live = order .. ':live'
local deadlines = order .. ':deadlines'
local seq = order .. ':seq'
local pool = ns .. ':wait:' .. scope
local total = pool .. ':live'
local policy = KEYS[1] .. ':capacity'
-- 在容量裁决时再次拒绝迟到的旧快照，按十进制字符串比较以免 Lua 数字截断大版本
-- 只保留一个运行租期，隔离恢复等待旧租约过期后也能接受回档后的配置
-- limit 仅提示释放时应唤醒哪个位置，实际名额在准入时按当前请求的限额裁决
local function current(revision, ttl, limit)
  if scope == '' then return true end
  local seen, previous = unpack(redis.call('HMGET', policy, 'revision', 'limit'))
  if seen and (#revision < #seen or (#revision == #seen and revision < seen)) then return false end
  if seen ~= revision or (limit and previous ~= limit) then
    redis.call('HSET', policy, 'revision', revision, 'limit', limit or '')
    redis.call('EXPIRE', policy, ttl)
  end
  return true
end
local function prune(now)
  local expired = redis.call('ZRANGEBYSCORE', live, '-inf', now)
  if #expired == 0 then return false end
  for _, id in ipairs(expired) do
    redis.call('ZREM', order, id)
    redis.call('HDEL', deadlines, id)
  end
  redis.call('ZREMRANGEBYSCORE', live, '-inf', now)
  return true
end
-- 每个排在前面的请求保留一个空位，多余名额可同时使用
local function allowed(now, free)
  if scope == '' then return true end
  local count = redis.call('ZCARD', order)
  if count == 0 then return ticket == '' end
  if prune(now) then count = redis.call('ZCARD', order) end
  if ticket ~= '' then
    local rank = redis.call('ZRANK', order, ticket)
    return rank and rank < free
  end
  if high == '1' then count = redis.call('ZCOUNT', order, '-inf', '(0') end
  return count < free
end
local function retry_slots(now)
  local limit = tonumber(redis.call('HGET', policy, 'limit'))
  if not limit or limit == 0 then return 1 end
  -- 队首始终可以复查，其他位置只在存在相应空位时复查
  return math.max(1, limit - redis.call('ZCOUNT', KEYS[1], '(' .. now, '+inf'))
end
local function wake(cancelled_rank)
  if scope == '' then return end
  local count = redis.call('ZCARD', order)
  if count == 0 or (cancelled_rank and cancelled_rank >= count) then return end
  local clock = redis.call('TIME')
  local now = tonumber(clock[1]) * 1000 + math.floor(tonumber(clock[2]) / 1000)
  local rank = retry_slots(now) - 1
  -- 取消只会让后方的请求前移，已获资格的队位无需重新选号
  if rank >= count or (cancelled_rank and rank < cancelled_rank) then return end
  local next_ticket = redis.call('ZRANGE', order, rank, rank)[1]
  redis.pcall('PUBLISH', pool .. ':notify', next_ticket)
end
local function leave()
  if ticket == '' then return end
  if redis.call('ZREM', order, ticket) == 0 then return end
  redis.call('ZREM', live, ticket)
  redis.call('ZREM', total, ticket)
  redis.call('HDEL', deadlines, ticket)
end
"#;

static POSITION: LazyLock<Script> = LazyLock::new(|| script(UPDATE));

const UPDATE: &str = r#"
if not coordinated then return -3 end
if ARGV[1] == 'cancel' then
  local rank = redis.call('ZRANK', order, ticket)
  if rank then leave() wake(rank) end
  return 0
end
if not current(ARGV[5], ARGV[6]) then return -3 end
local clock = redis.call('TIME')
local now = tonumber(clock[1]) * 1000 + math.floor(tonumber(clock[2]) / 1000)
prune(now)
local deadline = now + tonumber(ARGV[2])
if deadline <= now then return -2 end
if ARGV[1] == 'join' then
  redis.call('ZREMRANGEBYSCORE', total, '-inf', now)
  -- 同池候选共用总队位，高优先级也不能越过总上限
  if redis.call('ZCARD', total) >= tonumber(ARGV[4]) then return -4 end
  local limit = tonumber(ARGV[3])
  if limit == 0 or (high ~= '1' and redis.call('ZCARD', order) >= limit) then return -1 end
  local rank = redis.call('INCR', seq)
  if high == '1' then rank = rank - 4503599627370496 end
  redis.call('ZADD', order, rank, ticket)
  redis.call('HSET', deadlines, ticket, deadline)
else
  local original = redis.call('HGET', deadlines, ticket)
  if not original then return -2 end
  deadline = math.min(deadline, tonumber(original))
end
local rank = redis.call('ZRANK', order, ticket)
if not rank then return -2 end
local ttl = tonumber(ARGV[7])
local expires = math.min(now + ttl, deadline)
redis.call('ZADD', live, expires, ticket)
redis.call('ZADD', total, expires, ticket)
-- 队位逐次续期，容器只在新建或剩余寿命不足一个完整租期时一起续期
-- 总表随每个队列续期，其到期时间不早于任一队列
if redis.call('PTTL', order) <= ttl then
  for _, key in ipairs({order, live, seq, deadlines, total}) do redis.call('PEXPIRE', key, ttl * 2) end
end
if rank == 0 or rank < retry_slots(now) then return 0 end
return rank
"#;

static DEPTHS: LazyLock<Script> = LazyLock::new(|| Script::new(DEPTHS_SCRIPT));
const DEPTHS_SCRIPT: &str = r#"
local clock = redis.call('TIME')
local now = tonumber(clock[1]) * 1000 + math.floor(tonumber(clock[2]) / 1000)
local depths = {}
for _, key in ipairs(KEYS) do
  depths[#depths+1] = redis.call('ZCOUNT', key, '(' .. now, '+inf')
end
return depths
"#;

/// 按 Redis 时钟统计尚未到期的租约或队位，只读，不回收过期项
pub(super) async fn live_counts<K>(
    connection: &ConnectionManager,
    keys: &[K],
    key_name: impl Fn(&K) -> Result<String, QueueRejection>,
) -> Result<Vec<usize>, QueueRejection> {
    let mut connection = connection.clone();
    let mut counts = Vec::with_capacity(keys.len());
    for batch in keys.chunks(super::ACCOUNT_STATE_READ_CONCURRENCY) {
        let mut command = DEPTHS.prepare_invoke();
        for key in batch {
            command.key(key_name(key)?);
        }
        counts.extend(
            command
                .invoke_async::<Vec<usize>>(&mut connection)
                .await
                .map_err(unavailable)?,
        );
    }
    Ok(counts)
}

pub(super) fn script(body: &str) -> Script {
    Script::new(&[COORDINATION, QUEUE, body].concat())
}

pub(super) fn args<'a>(
    scope: &'a str,
    ticket: &'a str,
    priority: WaitPriority,
    generation: &'a str,
    namespace: &'a str,
) -> impl ToRedisArgs + 'a {
    (
        scope,
        ticket,
        u8::from(priority == WaitPriority::High),
        generation,
        namespace,
    )
}

type Listeners = Arc<Mutex<HashMap<String, Arc<Notify>>>>;

struct Queue<K> {
    client: redis::Client,
    connection: ConnectionManager,
    namespace: String,
    scope: &'static str,
    instance: RedisClusterInstance,
    id: fn(&K) -> &str,
    listeners: Listeners,
    stop: OnceLock<oneshot::Sender<()>>,
}

pub(super) fn shared<K: Clone + Eq + std::hash::Hash + Send + Sync + 'static>(
    client: &redis::Client,
    connection: &ConnectionManager,
    namespace: &str,
    scope: &'static str,
    instance: &RedisClusterInstance,
    id: fn(&K) -> &str,
) -> ConcurrencyWaitQueue<K> {
    ConcurrencyWaitQueue::shared(Arc::new(Queue {
        client: client.clone(),
        connection: connection.clone(),
        namespace: namespace.to_owned(),
        scope,
        instance: instance.clone(),
        id,
        listeners: Listeners::default(),
        stop: OnceLock::new(),
    }))
}

impl<K> Queue<K> {
    fn active(&self, key: &K) -> Result<String, QueueRejection> {
        let fingerprint = resource_fingerprint("wait queue", (self.id)(key))
            .map_err(|_| QueueRejection::Unavailable)?;
        let prefix = if self.scope == "client" { "" } else { "lease:" };
        Ok(format!(
            "{}:{prefix}{}:{{{fingerprint}}}:active",
            self.namespace, self.scope
        ))
    }

    // 每个队列所有者只订阅一次，通知丢失由 Core 的有界重查覆盖
    fn listen(&self) {
        self.stop.get_or_init(|| {
            let (stop, closed) = oneshot::channel();
            let client = self.client.clone();
            let channel = format!("{}:wait:{}:notify", self.namespace, self.scope);
            let listeners = self.listeners.clone();
            tokio::spawn(async move {
                let listen = async {
                    loop {
                        if let Ok(mut sub) = client.get_async_pubsub().await
                            && sub.subscribe(&channel).await.is_ok()
                        {
                            // 建连或重连期间可能已经释放名额，订阅生效后立即复查在等的本机请求
                            for notify in listeners
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .values()
                            {
                                notify.notify_one();
                            }
                            let mut messages = sub.into_on_message();
                            while let Some(message) = messages.next().await {
                                if let Ok(token) = std::str::from_utf8(message.get_payload_bytes())
                                    && let Some(notify) = listeners
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                                        .get(token)
                                {
                                    notify.notify_one();
                                }
                            }
                        }
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                };
                tokio::select! { _ = closed => (), () = listen => () }
            });
            stop
        });
    }
}

impl<K: Clone + Send + Sync> SharedWaitQueue<K> for Queue<K> {
    fn depths<'a>(&'a self, keys: &'a [K]) -> BoxFuture<'a, Result<Vec<usize>, QueueRejection>> {
        Box::pin(async move {
            live_counts(&self.connection, keys, |key| {
                let mut name = self.active(key)?;
                name.push_str(":wait:live");
                Ok(name)
            })
            .await
        })
    }

    fn enqueue<'a>(
        &'a self,
        key: &'a K,
        priority: WaitPriority,
        revision: Option<NonZeroU64>,
        max_waiting: u32,
        max_total: usize,
        remaining: Duration,
    ) -> BoxFuture<'a, Result<SharedEnqueue<K>, QueueRejection>> {
        Box::pin(async move {
            let active = self.active(key)?;
            self.listen();
            let class = if priority == WaitPriority::High {
                "H"
            } else {
                "N"
            };
            let token = format!("{class}:{}:{}", self.instance.id, Uuid::new_v4().simple());
            let notify = Arc::new(Notify::new());
            self.listeners
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(token.clone(), notify.clone());
            // 发送前即由 Drop 接管取消，回包丢失仍有独立存活期
            let mut ticket = Ticket {
                connection: self.connection.clone(),
                namespace: self.namespace.clone(),
                generation: self.instance.generation.clone(),
                active,
                scope: self.scope,
                token,
                priority,
                revision,
                notify,
                listeners: self.listeners.clone(),
                armed: true,
            };
            let result = ticket
                .update("join", remaining, max_waiting, max_total)
                .await;
            if matches!(
                result,
                Ok(None) | Err(QueueRejection::Full | QueueRejection::Timeout)
            ) {
                ticket.armed = false;
            }
            let Some(eligible) = result? else {
                return Ok(SharedEnqueue::KeyFull);
            };
            Ok(SharedEnqueue::Joined(SharedPosition {
                key: key.clone(),
                eligible,
                ticket: Box::new(ticket),
            }))
        })
    }
}

struct Ticket {
    connection: ConnectionManager,
    namespace: String,
    generation: Arc<str>,
    active: String,
    scope: &'static str,
    token: String,
    priority: WaitPriority,
    revision: Option<NonZeroU64>,
    notify: Arc<Notify>,
    listeners: Listeners,
    armed: bool,
}

impl Ticket {
    // 仅 join 因单个候选已满返回 None，已有队位的刷新必须明确返回资格
    async fn update(
        &self,
        action: &str,
        remaining: Duration,
        max_waiting: u32,
        max_total: usize,
    ) -> Result<Option<bool>, QueueRejection> {
        let mut connection = self.connection.clone();
        let rank = POSITION
            .key(&self.active)
            .arg(action)
            .arg(u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX))
            .arg(max_waiting)
            .arg(max_total)
            .arg(self.revision.map_or(0, NonZeroU64::get))
            .arg(gateway_core::lifecycle::REQUEST_LEASE_TTL.as_secs())
            .arg(POSITION_TTL.as_millis() as u64)
            .arg(args(
                self.scope,
                &self.token,
                self.priority,
                &self.generation,
                &self.namespace,
            ))
            .invoke_async::<i64>(&mut connection)
            .await
            .map_err(unavailable)?;
        match rank {
            0 => Ok(Some(true)),
            1.. => Ok(Some(false)),
            -1 if action == "join" => Ok(None),
            -4 if action == "join" => Err(QueueRejection::Full),
            -2 => Err(QueueRejection::Timeout),
            _ => Err(QueueRejection::Unavailable),
        }
    }
}

impl SharedWaitTicket for Ticket {
    fn token(&self) -> &str {
        &self.token
    }

    fn acquired(&mut self) {
        self.armed = false;
    }

    fn notified(&self) -> BoxFuture<'_, ()> {
        Box::pin(self.notify.notified())
    }

    fn refresh(&self, remaining: Duration) -> BoxFuture<'_, Result<bool, QueueRejection>> {
        Box::pin(async move {
            self.update("refresh", remaining, 0, 0)
                .await?
                .ok_or(QueueRejection::Unavailable)
        })
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        self.listeners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.token);
        if self.armed
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let mut connection = self.connection.clone();
            let active = self.active.clone();
            let namespace = self.namespace.clone();
            let generation = self.generation.clone();
            let scope = self.scope;
            let token = self.token.clone();
            let priority = self.priority;
            runtime.spawn(async move {
                if let Err(error) = POSITION
                    .key(active)
                    .arg("cancel")
                    .arg(args(scope, &token, priority, &generation, &namespace))
                    .invoke_async::<i64>(&mut connection)
                    .await
                {
                    tracing::warn!(%error, "共享队位取消失败，等待过期回收");
                }
            });
        }
    }
}

fn unavailable(error: redis::RedisError) -> QueueRejection {
    tracing::warn!(%error, "共享等待队列不可用");
    QueueRejection::Unavailable
}
