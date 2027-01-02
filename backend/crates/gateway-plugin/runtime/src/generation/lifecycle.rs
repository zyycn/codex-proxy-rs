//! 串行准备插件代次，管理候选的弱索引及实例与整体排空

use std::{
    collections::BTreeMap,
    sync::{Arc, Weak},
    time::Duration,
};

use gateway_admin::model::{AdminError, Revision, problem::RuntimeError};
use gateway_core::{lifecycle::CancellationToken, routing::extensions::ExtensionSetReference};
use tokio::sync::{Mutex, MutexGuard};

use super::set::{PreparedInstance, PreparedSet};
use crate::RpcSession;

const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
type InstanceIndex = BTreeMap<String, Weak<PreparedInstance>>;
type SetIndex = BTreeMap<String, Weak<PreparedSet>>;

/// 只有准备与排空访问实例索引，直接用它串行准备；代次查询不等待准备阶段的外部 I/O
#[derive(Default)]
pub(super) struct Generations {
    preparing: Mutex<InstanceIndex>,
    sets: Mutex<SetIndex>,
    pub(super) shutting_down: CancellationToken,
    shutdown_lock: Mutex<()>,
}

impl Generations {
    pub(super) async fn begin_preparation(
        &self,
    ) -> Result<MutexGuard<'_, InstanceIndex>, AdminError> {
        let instances = self.preparing.lock().await;
        if self.shutting_down.is_cancelled() {
            return Err(RuntimeError::ShuttingDown.into());
        }
        Ok(instances)
    }

    pub(super) async fn reusable(&self, fingerprint: &str) -> Option<Arc<PreparedSet>> {
        let mut sets = self.sets.lock().await;
        sets.retain(|_, set| set.strong_count() > 0);
        sets.get(fingerprint)
            .and_then(Weak::upgrade)
            .filter(|set| set.sessions_ready())
    }

    pub(super) async fn register(
        &self,
        fingerprint: String,
        set: Arc<PreparedSet>,
    ) -> ExtensionSetReference {
        self.sets
            .lock()
            .await
            .insert(fingerprint, Arc::downgrade(&set));
        ExtensionSetReference::new(set.id.clone(), set)
    }

    pub(super) async fn resolve(
        &self,
        reference: &ExtensionSetReference,
    ) -> Result<Arc<PreparedSet>, AdminError> {
        self.sets
            .lock()
            .await
            .values()
            .filter_map(Weak::upgrade)
            .find(|set| set.id == *reference.id())
            .ok_or_else(|| RuntimeError::CandidateExpired.into())
    }

    pub(super) async fn live_sets(&self) -> Vec<Arc<PreparedSet>> {
        let mut sets = self.sets.lock().await;
        sets.retain(|_, set| set.strong_count() > 0);
        sets.values().filter_map(Weak::upgrade).collect()
    }

    pub(super) async fn quiesce_instance(
        &self,
        instance_id: &str,
        artifact_sha256: &str,
        revision: Revision,
    ) {
        let sessions = {
            // 与候选准备串行取样，实例索引也覆盖发布集合释放后仍由维护任务持有的会话
            self.preparing
                .lock()
                .await
                .values()
                .filter_map(Weak::upgrade)
                .filter(|prepared| {
                    prepared.instance_id == instance_id
                        && (prepared.revision < revision
                            || (prepared.revision == revision
                                && prepared.artifact_sha256 == artifact_sha256))
                })
                .map(|prepared| Arc::clone(&prepared.session))
                .collect()
        };
        shutdown_sessions(sessions).await;
    }

    pub(super) async fn shutdown(&self) {
        self.shutting_down.cancel();
        let _shutdown = self.shutdown_lock.lock().await;
        let mut instances = self.preparing.lock().await;
        let sets = {
            let mut index = self.sets.lock().await;
            let sets = index.values().filter_map(Weak::upgrade).collect::<Vec<_>>();
            index.clear();
            sets
        };
        instances.clear();
        // 同一实例可能被多个仍在使用的代次引用，整个运行时只排空一次
        let mut sessions = Vec::new();
        for set in &sets {
            for instance in &set.sessions {
                if !sessions
                    .iter()
                    .any(|session| Arc::ptr_eq(session, &instance.session))
                {
                    sessions.push(Arc::clone(&instance.session));
                }
            }
        }
        shutdown_sessions(sessions).await;
    }
}

async fn shutdown_sessions(sessions: Vec<Arc<RpcSession>>) {
    for session in &sessions {
        session.quiesce();
    }
    let deadline = tokio::time::Instant::now() + SHUTDOWN_GRACE;
    futures::future::join_all(
        sessions
            .iter()
            .map(|session| session.shutdown_until(deadline)),
    )
    .await;
}
