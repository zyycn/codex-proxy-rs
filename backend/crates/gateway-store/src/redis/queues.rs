//! 在同一组准入与账号租约仓库上读取实时运行计数

use super::{RedisClientAdmissionRepository, RedisCredentialLeaseRepository};
use async_trait::async_trait;
use gateway_admin::model::observability::QueueCounts;
use std::sync::Arc;

/// 与准入、选号共享同一组单机订阅和集群命名空间
pub struct RedisQueueStore {
    leases: RedisCredentialLeaseRepository,
    admissions: Arc<RedisClientAdmissionRepository>,
}

impl RedisQueueStore {
    #[must_use]
    pub const fn new(
        leases: RedisCredentialLeaseRepository,
        admissions: Arc<RedisClientAdmissionRepository>,
    ) -> Self {
        Self { leases, admissions }
    }
}

fn queue_counts(
    len: usize,
    waiting: Option<Vec<usize>>,
    active: Option<Vec<usize>>,
) -> Vec<QueueCounts> {
    (0..len)
        .map(|index| QueueCounts {
            waiting: waiting.as_ref().and_then(|v| v.get(index)).copied(),
            in_flight: active.as_ref().and_then(|v| v.get(index)).copied(),
        })
        .collect()
}

#[async_trait]
impl gateway_admin::ports::store::QueueStore for RedisQueueStore {
    async fn accounts(
        &self,
        ids: &[gateway_core::account::ProviderAccountId],
        pool: gateway_core::provider_ports::ProviderConcurrencyPool,
    ) -> Vec<QueueCounts> {
        if ids.is_empty() {
            return Vec::new();
        }
        let (waiting, active) = tokio::join!(
            self.leases.waiting_counts(ids, pool),
            self.leases.active_counts(ids, pool)
        );
        queue_counts(ids.len(), waiting, active)
    }

    async fn keys(&self, ids: &[gateway_core::policy::ClientApiKeyId]) -> Vec<QueueCounts> {
        use gateway_core::engine::admission::ClientAdmissionPort;
        if ids.is_empty() {
            return Vec::new();
        }
        let queue = self.admissions.admission_wait_queue();
        let (waiting, active) = tokio::join!(queue.depths(ids), self.admissions.active_counts(ids));
        queue_counts(ids.len(), waiting.ok(), active)
    }
}
