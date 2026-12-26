//! Key 与账号租约共用的 Redis 命令，装配时绑定协调范围和原子脚本

use std::num::NonZeroU64;

use gateway_core::{
    concurrency::{QueueClaim, WaitPriority},
    lifecycle::REQUEST_LEASE_TTL,
};
use redis::{Script, ScriptInvocation, ToRedisArgs, aio::ConnectionManager};

use super::{RedisClusterInstance, wait_queue};

// Key 和账号准入使用同一个滚动窗口和 Redis 时钟
// 回收余量只影响 Redis 键的存活时间，不延长名额或计数的有效期
pub(super) const ADMISSION_TIME: &str = r#"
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

pub(super) const RPM_REMAINING: &str = r#"
local function rpm_remaining(key, limit)
  redis.call('ZREMRANGEBYSCORE', key, '-inf', now_ms - rpm_window_ms)
  return limit > 0 and limit - redis.call('ZCARD', key) or math.huge
end
"#;

const RELEASE: &str = r#"
if not coordinated then return 0 end
local removed = redis.call('ZREM', KEYS[1], ARGV[1])
if removed == 1 then
  if KEYS[2] then redis.call('DEL', KEYS[2]) end
  if shared then wake() end
end
return removed
"#;

struct Scripts {
    acquire: Script,
    renew: Script,
    release: Script,
}

pub(super) struct LeaseScripts {
    standalone: Scripts,
    shared: Scripts,
}

impl LeaseScripts {
    // 两种部署共用租约规则，单机不加载队列逻辑，集群缺少参数时不能跳过代次校验
    pub(super) fn new(acquire: &str, renew: &str) -> Self {
        let local =
            |body: &str| Script::new(&["local shared, coordinated = false, true\n", body].concat());
        Self {
            standalone: Scripts {
                acquire: local(acquire),
                renew: local(renew),
                release: local(RELEASE),
            },
            shared: Scripts {
                acquire: wait_queue::script(acquire),
                renew: Script::new(&[wait_queue::COORDINATION, renew].concat()),
                release: wait_queue::script(RELEASE),
            },
        }
    }

    pub(super) fn bind(&'static self, instance: Option<&RedisClusterInstance>) -> LeaseCommands {
        LeaseCommands {
            scripts: if instance.is_some() {
                &self.shared
            } else {
                &self.standalone
            },
            instance: instance.cloned(),
        }
    }
}

#[derive(Clone)]
pub(super) struct LeaseCommands {
    scripts: &'static Scripts,
    instance: Option<RedisClusterInstance>,
}

impl LeaseCommands {
    pub(super) fn instance_id(&self) -> Option<&str> {
        self.instance.as_ref().map(|instance| instance.id.as_ref())
    }

    // 通知会广播给所有副本，其他进程不能代替请求所属进程取得名额
    pub(super) fn owns(&self, claim: &QueueClaim) -> bool {
        let (Some(instance), Some(ticket)) = (self.instance_id(), claim.token.as_deref()) else {
            return true;
        };
        ticket
            .split_once(':')
            .and_then(|(_, token)| token.rsplit_once(':'))
            .is_some_and(|(owner, _)| owner == instance)
    }

    // 脚本引用须在请求取消后仍有效，后台清理任务会接管尚未收到回执的命令
    pub(super) fn acquire(
        &self,
        namespace: &str,
        scope: &str,
        claim: Option<&QueueClaim>,
        keys: impl ToRedisArgs,
        arguments: impl ToRedisArgs,
    ) -> ScriptInvocation<'static> {
        let mut command = self.scripts.acquire.key(keys);
        command.arg(arguments);
        if let Some(instance) = &self.instance {
            command
                .arg(
                    claim
                        .and_then(|claim| claim.revision)
                        .map_or(0, NonZeroU64::get),
                )
                .arg(REQUEST_LEASE_TTL.as_secs())
                .arg(wait_queue::args(
                    scope,
                    claim
                        .and_then(|claim| claim.token.as_deref())
                        .unwrap_or_default(),
                    claim.map_or(WaitPriority::Normal, |claim| claim.priority),
                    &instance.generation,
                    namespace,
                ));
        }
        command
    }

    pub(super) fn renew(
        &self,
        namespace: &str,
        keys: impl ToRedisArgs,
        member: &str,
        ttl_ms: u64,
    ) -> ScriptInvocation<'static> {
        let mut command = self.scripts.renew.key(keys);
        command.arg(member).arg(ttl_ms);
        if let Some(instance) = &self.instance {
            command.arg(instance.generation.as_ref()).arg(namespace);
        }
        command
    }

    pub(super) async fn release(
        &self,
        connection: &mut ConnectionManager,
        namespace: &str,
        scope: &str,
        active: &str,
        member: &str,
        detail: Option<&str>,
    ) -> redis::RedisResult<bool> {
        // 只有需要原子清理明细或唤醒队列的释放才执行脚本
        let removed: i64 = if self.instance.is_none() && detail.is_none() {
            redis::cmd("ZREM")
                .arg(active)
                .arg(member)
                .query_async(connection)
                .await?
        } else {
            let mut command = self.scripts.release.key(active);
            command.key(detail).arg(member);
            if let Some(instance) = &self.instance {
                command.arg(wait_queue::args(
                    scope,
                    "",
                    WaitPriority::Normal,
                    &instance.generation,
                    namespace,
                ));
            }
            command.invoke_async(connection).await?
        };
        Ok(removed == 1)
    }
}
