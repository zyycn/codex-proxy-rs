//! 共享有状态实例的迁移屏障，维护调用单独竞争实例执行权

use std::{
    sync::{Arc, Weak},
    time::Duration,
};

use gateway_admin::{
    model::Revision,
    ports::plugins::{PluginCallGuard, PluginStateStore},
};
use gateway_plugin_sdk::{Handshake, Stage};
use tokio::sync::{Mutex, OwnedSemaphorePermit};

use super::{RpcError, Shared};

type Guard = Arc<dyn PluginCallGuard>;

pub(super) struct CallAdmission {
    pub slot: Arc<OwnedSemaphorePermit>,
    pub execution: OwnedSemaphorePermit,
    pub barrier: Option<Guard>,
}

pub(super) struct InstanceBarrier {
    store: Arc<dyn PluginStateStore>,
    revision: Revision,
    stateful: bool,
    active: Mutex<Option<Weak<dyn PluginCallGuard>>>,
}

impl InstanceBarrier {
    pub fn new(store: Arc<dyn PluginStateStore>, revision: Revision, stateful: bool) -> Self {
        Self {
            store,
            revision,
            stateful,
            active: Mutex::default(),
        }
    }

    pub async fn enter(
        &self,
        handshake: &Handshake,
        stage: Stage,
        shared: &Arc<Shared>,
    ) -> Result<Option<Guard>, RpcError> {
        let maintenance = stage == Stage::Maintenance;
        if maintenance {
            return self.acquire(handshake, true, shared).await.map(Some);
        }
        // 注册和迁移运行在尚未发布的候选集，迁移本身已持有独占锁
        if !self.stateful || matches!(stage, Stage::Registration | Stage::Configuration) {
            return Ok(None);
        }
        let mut active = self.active.lock().await;
        if let Some(guard) = active.as_ref().and_then(Weak::upgrade) {
            drop(active);
            return match guard.check(true).await {
                Ok(true) => Ok(Some(guard)),
                Ok(false) | Err(_) => Err(RpcError::Closed(None)),
            };
        }
        let guard = self.acquire(handshake, false, shared).await?;
        *active = Some(Arc::downgrade(&guard));
        Ok(Some(guard))
    }

    async fn acquire(
        &self,
        handshake: &Handshake,
        maintenance: bool,
        shared: &Arc<Shared>,
    ) -> Result<Guard, RpcError> {
        let guard = self
            .store
            .enter_call(
                &handshake.instance_id,
                &handshake.artifact_sha256,
                self.revision,
                maintenance,
            )
            .await
            .map_err(|_| RpcError::Closed(None))?
            .ok_or(RpcError::Overloaded)?;
        let lease = Arc::downgrade(&guard);
        let session = Arc::downgrade(shared);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let Some(guard) = lease.upgrade() else {
                    return;
                };
                if !matches!(
                    tokio::time::timeout(Duration::from_secs(3), guard.check(maintenance)).await,
                    Ok(Ok(true))
                ) {
                    // 失去锁会话后立即撤销回调并回收子进程，失联节点不能继续操作
                    if let Some(session) = session.upgrade() {
                        session.fail(RpcError::Closed(None));
                    }
                    return;
                }
            }
        });
        Ok(guard)
    }
}
