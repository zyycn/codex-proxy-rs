//! 按客户端、逻辑会话和策略版本隔离的失败计数与冻结倒计时

use std::{sync::LazyLock, time::Duration};

use futures::future::BoxFuture;
use gateway_core::{
    engine::session_protection::{
        SessionFailureLimits, SessionProtectionKey, SessionProtectionState, SessionProtectionStore,
    },
    error::{StoreError, StoreErrorKind},
};
use redis::{Script, aio::ConnectionManager};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::namespace;
use crate::StoreResult;

static LOAD: LazyLock<Script> = LazyLock::new(|| {
    Script::new(
        r#"
local ttl = redis.call('PTTL', KEYS[2])
if ttl >= 0 then return {math.max(1, ttl), false} end
return {0, redis.call('HGET', KEYS[1], 'version')}
"#,
    )
});

static FAILURE: LazyLock<Script> = LazyLock::new(|| {
    Script::new(
        r#"
if redis.call('EXISTS', KEYS[2]) == 1 then return 1 end
local count = redis.call('HINCRBY', KEYS[1], 'count', 1)
if count >= tonumber(ARGV[2]) then
  redis.call('SET', KEYS[2], '1', 'EX', ARGV[4])
  redis.call('DEL', KEYS[1])
  return 1
end
redis.call('HSET', KEYS[1], 'version', ARGV[1])
redis.call('EXPIRE', KEYS[1], ARGV[3])
return 0
"#,
    )
});

static SUCCESS: LazyLock<Script> = LazyLock::new(|| {
    Script::new(
        r#"
if redis.call('HGET', KEYS[1], 'version') == ARGV[1] then
  return redis.call('DEL', KEYS[1])
end
return 0
"#,
    )
});

pub struct RedisSessionProtectionRepository {
    connection: ConnectionManager,
    namespace: String,
}

impl RedisSessionProtectionRepository {
    pub fn new(connection: ConnectionManager, key_namespace: &str) -> StoreResult<Self> {
        Ok(Self {
            connection,
            namespace: format!("{}:session-protection:v1", namespace(key_namespace)?),
        })
    }

    fn prefix(&self, key: &SessionProtectionKey) -> String {
        let mut digest = Sha256::new();
        for part in [key.client_key_id.as_str(), key.session_id.as_str()] {
            digest.update((part.len() as u64).to_be_bytes());
            digest.update(part.as_bytes());
        }
        format!(
            "{}:{{{}}}:{}",
            self.namespace,
            hex::encode(digest.finalize()),
            key.revision
        )
    }
}

impl SessionProtectionStore for RedisSessionProtectionRepository {
    fn load<'a>(
        &'a self,
        key: &'a SessionProtectionKey,
    ) -> BoxFuture<'a, Result<SessionProtectionState, StoreError>> {
        Box::pin(async move {
            let prefix = self.prefix(key);
            let (ttl, version): (u64, Option<Vec<u8>>) = LOAD
                .key(format!("{prefix}:failures"))
                .key(format!("{prefix}:frozen"))
                .invoke_async(&mut self.connection.clone())
                .await
                .map_err(unavailable)?;
            if ttl > 0 {
                return Ok(SessionProtectionState::Frozen(Duration::from_millis(ttl)));
            }
            let last_failure = version
                .as_deref()
                .map(Uuid::from_slice)
                .transpose()
                .map_err(|error| StoreError::caused_by(StoreErrorKind::InvalidData, error))?;
            Ok(SessionProtectionState::Active { last_failure })
        })
    }

    fn failure<'a>(
        &'a self,
        key: &'a SessionProtectionKey,
        version: Uuid,
        limits: SessionFailureLimits,
    ) -> BoxFuture<'a, Result<bool, StoreError>> {
        Box::pin(async move {
            let prefix = self.prefix(key);
            FAILURE
                .key(format!("{prefix}:failures"))
                .key(format!("{prefix}:frozen"))
                .arg(version.as_bytes().as_slice())
                .arg(limits.threshold)
                .arg(limits.window.as_secs())
                .arg(limits.duration.as_secs())
                .invoke_async(&mut self.connection.clone())
                .await
                .map_err(unavailable)
        })
    }

    fn success<'a>(
        &'a self,
        key: &'a SessionProtectionKey,
        expected: Uuid,
    ) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            SUCCESS
                .key(format!("{}:failures", self.prefix(key)))
                .arg(expected.as_bytes().as_slice())
                .invoke_async::<i64>(&mut self.connection.clone())
                .await
                .map(|_| ())
                .map_err(unavailable)
        })
    }
}

fn unavailable(error: redis::RedisError) -> StoreError {
    StoreError::caused_by(StoreErrorKind::Unavailable, error)
}
