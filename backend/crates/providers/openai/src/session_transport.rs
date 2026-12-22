//! 按客户端线程维护 WS 失败预算，空闲过期后释放状态

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use gateway_core::provider_ports::ProviderSessionAffinityKey;
use tokio::time::Instant;

const WEBSOCKET_COOLDOWN: Duration = Duration::from_mins(5);
const SESSION_IDLE_RETENTION: Duration = Duration::from_secs(8 * 60 * 60);
const MAX_SESSION_TRANSPORTS: usize = 16_384;

#[derive(Clone, Default)]
pub(crate) struct CodexSessionTransportRecovery {
    sessions: Arc<Mutex<HashMap<ProviderSessionAffinityKey, SessionTransport>>>,
}

struct SessionTransport {
    state: TransportState,
    last_used: Instant,
}

enum TransportState {
    WebSocket { failures: u32 },
    Cooldown { since: Instant, duration: Duration },
    Http,
}

impl SessionTransport {
    fn expired(&self, now: Instant, fresh_request: bool) -> bool {
        if let TransportState::Cooldown { since, duration } = self.state {
            // 活跃的 HTTP 流量不能延长冷却，长 Retry-After 也不能被空闲回收提前截断
            if now.saturating_duration_since(since) < duration {
                return false;
            }
            if fresh_request {
                return true;
            }
        }
        now.saturating_duration_since(self.last_used) >= SESSION_IDLE_RETENTION
    }
}

impl CodexSessionTransportRecovery {
    pub(crate) fn uses_http(&self, key: &ProviderSessionAffinityKey, fresh_request: bool) -> bool {
        let now = Instant::now();
        let mut sessions = self.lock();
        let Some(session) = sessions.get_mut(key) else {
            return false;
        };
        // 只让新请求重新尝试 WS；同一次执行中的恢复不能切回原传输
        if session.expired(now, fresh_request) {
            sessions.remove(key);
            return false;
        }
        session.last_used = now;
        !matches!(session.state, TransportState::WebSocket { .. })
    }

    /// 返回连续失败是否已耗尽首发加重试预算
    pub(crate) fn record_websocket_failure(
        &self,
        key: &ProviderSessionAffinityKey,
        max_retries: u32,
        retry_after: Option<Duration>,
    ) -> bool {
        self.update(key, |session| {
            // 已降级后到达的旧连接失败不重新计时
            if let TransportState::WebSocket { failures } = &mut session.state {
                if *failures < max_retries {
                    *failures += 1;
                    return false;
                }
                session.state = TransportState::Cooldown {
                    since: Instant::now(),
                    duration: retry_after.unwrap_or_default().max(WEBSOCKET_COOLDOWN),
                };
            }
            true
        })
    }

    pub(crate) fn disable_websocket(&self, key: &ProviderSessionAffinityKey) {
        self.update(key, |session| session.state = TransportState::Http);
    }

    pub(crate) fn websocket_succeeded(&self, key: &ProviderSessionAffinityKey) {
        // 并发的早先请求和强制 WS 续接不能撤销已生效的降级
        self.update(key, |session| {
            if let TransportState::WebSocket { failures } = &mut session.state {
                *failures = 0;
            }
        });
    }

    fn update<T>(
        &self,
        key: &ProviderSessionAffinityKey,
        update: impl FnOnce(&mut SessionTransport) -> T,
    ) -> T {
        let now = Instant::now();
        let mut sessions = self.lock();
        let mut session = sessions
            .remove(key)
            .filter(|s| !s.expired(now, false))
            .unwrap_or(SessionTransport {
                state: TransportState::WebSocket { failures: 0 },
                last_used: now,
            });
        let result = update(&mut session);
        if matches!(session.state, TransportState::WebSocket { failures: 0 }) {
            return result;
        }
        session.last_used = now;
        if sessions.len() >= MAX_SESSION_TRANSPORTS {
            sessions.retain(|_, session| !session.expired(now, true));
            if sessions.len() >= MAX_SESSION_TRANSPORTS
                && let Some(oldest) = sessions
                    .iter()
                    .min_by_key(|(_, session)| session.last_used)
                    .map(|(key, _)| key.clone())
            {
                sessions.remove(&oldest);
            }
        }
        sessions.insert(key.clone(), session);
        result
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<ProviderSessionAffinityKey, SessionTransport>> {
        self.sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}
