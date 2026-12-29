//! 按所属会话保留、复用与回收插件受管上游连接

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use gateway_host::outbound::ManagedWebSocket;
use gateway_plugin_sdk::{ErrorCode, PluginFault};
use tokio::time::Instant;

const MAX_IDLE_CONNECTIONS: usize = 64;
const IDLE_TIMEOUT: Duration = Duration::from_secs(30 * 60);

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ConnectionOwner {
    pub client_key_id: String,
    pub account_id: String,
    pub credential_revision: u64,
}

/// 每个适配器进程身份独立持有连接；取出即独占，失败或取消不会归还半完成会话
#[derive(Default)]
pub(crate) struct ConnectionPool {
    idle: Mutex<BTreeMap<String, IdleConnection>>,
}

struct IdleConnection {
    owner: ConnectionOwner,
    // 对端断开后仅保留归属，直到原期限或首次取回
    socket: Option<(String, ManagedWebSocket)>,
    deadline: Instant,
    expires: tokio::task::JoinHandle<()>,
}

impl Drop for IdleConnection {
    fn drop(&mut self) {
        self.expires.abort();
    }
}

impl ConnectionPool {
    pub(crate) fn take(
        &self,
        id: &str,
        owner: &ConnectionOwner,
    ) -> Result<Option<(String, ManagedWebSocket)>, PluginFault> {
        let mut idle = self
            .idle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !idle
            .get(id)
            .is_some_and(|entry| entry.owner == *owner && entry.deadline > Instant::now())
        {
            return Err(PluginFault::new(
                ErrorCode::Rejected,
                "upstream continuation connection is unavailable",
            ));
        }
        Ok(idle.remove(id).and_then(|mut entry| entry.socket.take()))
    }

    pub(crate) fn put(
        self: &Arc<Self>,
        owner: ConnectionOwner,
        socket: (String, ManagedWebSocket),
    ) -> Result<String, PluginFault> {
        let mut idle = self
            .idle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        if idle.len() >= MAX_IDLE_CONNECTIONS {
            // 失效记录也受容量约束，优先让位给新连接
            let oldest = idle
                .iter()
                .filter(|(_, entry)| {
                    entry.deadline <= now
                        || entry
                            .socket
                            .as_ref()
                            .is_none_or(|(_, socket)| socket.is_closed())
                })
                .min_by_key(|(_, entry)| entry.deadline)
                .map(|(id, _)| id.clone());
            if let Some(id) = oldest {
                idle.remove(&id);
            } else {
                return Err(PluginFault::new(
                    ErrorCode::Capacity,
                    "upstream continuation capacity exhausted",
                ));
            }
        }
        let id = uuid::Uuid::new_v4().to_string();
        let weak = Arc::downgrade(self);
        let expired_id = id.clone();
        let deadline = now + IDLE_TIMEOUT;
        let closed = socket.1.closed();
        let expires = tokio::spawn(async move {
            if tokio::time::timeout_at(deadline, closed).await.is_ok() {
                if let Some(pool) = weak.upgrade()
                    && let Some(entry) = pool
                        .idle
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .get_mut(&expired_id)
                {
                    entry.socket.take();
                }
                tokio::time::sleep_until(deadline).await;
            }
            if let Some(pool) = weak.upgrade() {
                pool.idle
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&expired_id);
            }
        });
        idle.insert(
            id.clone(),
            IdleConnection {
                owner,
                socket: Some(socket),
                deadline,
                expires,
            },
        );
        Ok(id)
    }
}
