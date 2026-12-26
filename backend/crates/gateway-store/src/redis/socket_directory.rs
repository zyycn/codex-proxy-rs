//! 集群 WebSocket 连接代次、一次性委托和出站代理物理容量

use std::{
    io,
    net::SocketAddr,
    sync::{Arc, LazyLock},
    time::Duration,
};

use async_trait::async_trait;
use gateway_core::upstream::{
    ProxySocketBudget, ProxySocketLease, SocketDirectory, SocketRegistration,
};
use redis::{AsyncCommands, Script, aio::ConnectionManager};
use tokio::sync::watch;
use uuid::Uuid;

use super::{namespace, resource_fingerprint};
use crate::StoreResult;

pub struct RedisSocketDirectory {
    connection: ConnectionManager,
    namespace: String,
    coordination: String,
    expected: Arc<str>,
}

impl RedisSocketDirectory {
    pub fn new(
        connection: ConnectionManager,
        key_namespace: &str,
        instance: &super::RedisClusterInstance,
    ) -> StoreResult<Self> {
        Ok(Self {
            connection,
            namespace: namespace(key_namespace)?,
            coordination: format!("{key_namespace}:coordination:v1"),
            expected: instance.generation.clone(),
        })
    }

    fn key(&self, kind: &str, value: &str) -> io::Result<String> {
        let digest = resource_fingerprint("socket", value).map_err(io::Error::other)?;
        Ok(format!("{}:ws:v1:{kind}:{digest}", self.namespace))
    }

    async fn register(
        &self,
        key: &str,
        value: &str,
        ttl: Duration,
        unique: bool,
    ) -> io::Result<()> {
        let result = REGISTER
            .key(key)
            .key(&self.coordination)
            .arg(self.expected.as_ref())
            .arg(value)
            .arg(ttl.as_secs())
            .arg(u8::from(unique))
            .invoke_async::<i32>(&mut self.connection.clone())
            .await
            .map_err(io::Error::other)?;
        match result {
            1 => Ok(()),
            0 => Err(io::ErrorKind::PermissionDenied.into()),
            _ => Err(io::ErrorKind::NotConnected.into()),
        }
    }
}

static REGISTER: LazyLock<Script> = LazyLock::new(|| {
    Script::new(
        r#"
if redis.call('GET', KEYS[2]) ~= ARGV[1] then return -1 end
if ARGV[4] == '1' and redis.call('EXISTS', KEYS[1]) == 1 then return 0 end
redis.call('SET', KEYS[1], ARGV[2], 'EX', ARGV[3])
return 1
"#,
    )
});

static LOOKUP: LazyLock<Script> = LazyLock::new(|| {
    Script::new(
        r#"
if redis.call('GET', KEYS[2]) ~= ARGV[1] then return nil end
return redis.call('GET', KEYS[1])
"#,
    )
});

static REDEEM: LazyLock<Script> = LazyLock::new(|| {
    Script::new(
        r#"
if redis.call('GET', KEYS[3]) ~= ARGV[3] or
   redis.call('GET', KEYS[1]) ~= ARGV[1] or
   redis.call('GET', KEYS[2]) ~= ARGV[2] then return 0 end
-- 保留已消费的尝试，重复申请不能重新签发
redis.call('SET', KEYS[1], '', 'KEEPTTL')
return 1
"#,
    )
});

// Redis 时钟统一判断到期，续期不能复活已经失效的成员
static CAPACITY: LazyLock<Script> = LazyLock::new(|| {
    Script::new(
        r#"
if redis.call('GET', KEYS[2]) ~= ARGV[4] then return -1 end
local clock = redis.call('TIME')
local now = clock[1] * 1000 + math.floor(clock[2] / 1000)
redis.call('ZREMRANGEBYSCORE', KEYS[1], '-inf', now)
local limit = tonumber(ARGV[2])
if limit < 0 then
    if not redis.call('ZSCORE', KEYS[1], ARGV[1]) then return -1 end
elseif limit > 0 and redis.call('ZCARD', KEYS[1]) >= limit then
    return 0
end
redis.call('ZADD', KEYS[1], now + ARGV[3], ARGV[1])
redis.call('PEXPIRE', KEYS[1], ARGV[3])
return 1
"#,
    )
});

const ADDRESS_TTL: Duration = Duration::from_secs(15);
const ATTEMPT_TTL: Duration = Duration::from_secs(30);
const RENEW_INTERVAL: Duration = Duration::from_secs(10);
const PROXY_TTL: Duration = RENEW_INTERVAL.saturating_mul(3);
const STORE_TIMEOUT: Duration = Duration::from_secs(5);

#[async_trait]
impl SocketDirectory for RedisSocketDirectory {
    async fn set_gateway_address(
        &self,
        instance: &str,
        address: Option<SocketAddr>,
    ) -> io::Result<()> {
        let key = self.key("gateway", instance)?;
        // 实例 ID 每次启动均不同，旧进程退出不会删除新进程的地址
        if let Some(address) = address {
            self.register(&key, &address.to_string(), ADDRESS_TTL, false)
                .await
        } else {
            self.connection
                .clone()
                .del(key)
                .await
                .map_err(io::Error::other)
        }
    }

    async fn gateway_address(&self, instance: &str) -> Option<SocketAddr> {
        LOOKUP
            .key(self.key("gateway", instance).ok()?)
            .key(&self.coordination)
            .arg(self.expected.as_ref())
            .invoke_async::<Option<String>>(&mut self.connection.clone())
            .await
            .ok()??
            .parse()
            .ok()
    }

    async fn publish(
        &self,
        socket: &str,
        generation: &str,
    ) -> io::Result<Box<dyn SocketRegistration>> {
        let key = self.key("owner", socket)?;
        self.register(
            &key,
            generation,
            super::native_continuation::CONTINUATION_TTL,
            false,
        )
        .await?;
        Ok(Box::new(Registration {
            connection: Some(self.connection.clone()),
            key,
            generation: generation.to_owned(),
        }))
    }

    async fn authorize(&self, attempt: &str, scope: &str) -> io::Result<()> {
        if scope.is_empty() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        self.register(&self.key("attempt", attempt)?, scope, ATTEMPT_TTL, true)
            .await
    }

    async fn redeem(
        &self,
        attempt: &str,
        scope: &str,
        socket: &str,
        generation: &str,
    ) -> io::Result<()> {
        let result = REDEEM
            .key(self.key("attempt", attempt)?)
            .key(self.key("owner", socket)?)
            .key(&self.coordination)
            .arg(scope)
            .arg(generation)
            .arg(self.expected.as_ref())
            .invoke_async::<bool>(&mut self.connection.clone())
            .await
            .map_err(io::Error::other)?;
        if result && !scope.is_empty() {
            Ok(())
        } else {
            Err(io::ErrorKind::PermissionDenied.into())
        }
    }
}

#[async_trait]
impl ProxySocketBudget for RedisSocketDirectory {
    async fn acquire_proxy(
        &self,
        proxy: &str,
        limit: usize,
    ) -> io::Result<Option<Box<dyn ProxySocketLease>>> {
        let key = self.key("proxy", proxy)?;
        let member = Uuid::new_v4().to_string();
        let mut connection = self.connection.clone();
        let mut claim = CAPACITY.prepare_invoke();
        claim.key(&key).key(&self.coordination).arg(&member);
        let result = tokio::time::timeout(
            STORE_TIMEOUT,
            claim
                .arg(limit)
                .arg(PROXY_TTL.as_millis() as u64)
                .arg(self.expected.as_ref())
                .invoke_async::<i32>(&mut connection),
        )
        .await
        .map_err(|_| io::ErrorKind::TimedOut)?
        .map_err(io::Error::other)?;
        match result {
            1 => {}
            0 => return Ok(None),
            _ => return Err(io::ErrorKind::NotConnected.into()),
        }
        let (alive, receiver) = watch::channel(());
        let coordination = self.coordination.clone();
        let expected = self.expected.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = alive.closed() => break,
                    () = tokio::time::sleep(RENEW_INTERVAL) => {}
                }
                let mut renew = CAPACITY.prepare_invoke();
                renew
                    .key(&key)
                    .key(&coordination)
                    .arg(&member)
                    .arg(-1)
                    .arg(PROXY_TTL.as_millis() as u64)
                    .arg(expected.as_ref());
                if !matches!(
                    tokio::time::timeout(STORE_TIMEOUT, renew.invoke_async::<i32>(&mut connection))
                        .await,
                    Ok(Ok(1))
                ) {
                    // 通知 socket 停止，失去续期时保留剩余 TTL，不能在物理关闭前放出名额
                    return;
                }
            }
            let _ = redis::cmd("ZREM")
                .arg(key)
                .arg(member)
                .query_async::<()>(&mut connection)
                .await;
        });
        Ok(Some(Box::new(ProxyLease(receiver))))
    }
}

struct ProxyLease(watch::Receiver<()>);

#[async_trait]
impl ProxySocketLease for ProxyLease {
    async fn lost(&self) {
        let _ = self.0.clone().changed().await;
    }
}

struct Registration {
    connection: Option<ConnectionManager>,
    key: String,
    generation: String,
}

impl SocketRegistration for Registration {
    fn superseded(mut self: Box<Self>) {
        self.connection = None;
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        let Some(mut connection) = self.connection.take() else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let key = std::mem::take(&mut self.key);
        let generation = std::mem::take(&mut self.generation);
        runtime.spawn(async move {
            let _ = redis::Script::new("if redis.call('GET', KEYS[1]) == ARGV[1] then return redis.call('DEL', KEYS[1]) end return 0")
                .key(key).arg(generation).invoke_async::<i32>(&mut connection).await;
        });
    }
}
