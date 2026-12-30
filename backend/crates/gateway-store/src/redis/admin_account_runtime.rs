//! Admin query service 使用的账号运行态组合 adapter

use std::collections::BTreeMap;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use gateway_admin::{
    model::{accounts::AccountRuntimeSnapshot, plugin_resources::QueueCounts},
    ports::store::{AccountRuntimeStore, AdminStoreResult},
};

use super::{
    CredentialLeaseRepository as _, RedisCredentialCooldownRepository,
    RedisCredentialLeaseRepository,
};

/// 只组合可丢失 Redis 事实；不持有 PostgreSQL，也不执行状态投影
#[derive(Clone)]
pub struct RedisAdminAccountRuntimeStore {
    cooldowns: RedisCredentialCooldownRepository,
    leases: RedisCredentialLeaseRepository,
}

impl RedisAdminAccountRuntimeStore {
    #[must_use]
    pub const fn new(
        cooldowns: RedisCredentialCooldownRepository,
        leases: RedisCredentialLeaseRepository,
    ) -> Self {
        Self { cooldowns, leases }
    }
}

#[async_trait]
impl AccountRuntimeStore for RedisAdminAccountRuntimeStore {
    async fn account_concurrency(
        &self,
        account_id: &str,
        offset: u64,
        limit: u32,
    ) -> AdminStoreResult<gateway_admin::model::accounts::AccountConcurrencyPage> {
        self.leases
            .account_concurrency(account_id, offset, limit)
            .await
            .map_err(|error| crate::admin_store_error("account concurrency", error))
    }

    async fn active_rate_limits(&self) -> AdminStoreResult<AccountRuntimeSnapshot> {
        self.cooldowns
            .active_cooldowns()
            .await
            .map_err(|error| crate::admin_store_error("account runtime", error))
    }

    async fn account_runtime(
        &self,
        account_ids: &[String],
    ) -> AdminStoreResult<AccountRuntimeSnapshot> {
        let mut snapshot = self.account_rate_limits(account_ids).await?;
        snapshot.in_flight = self
            .leases
            .credential_runtime_signals(account_ids)
            .await
            .ok()
            .map(|signals| {
                signals
                    .into_iter()
                    .map(|signal| (signal.resource_id, u64::from(signal.in_flight)))
                    .collect()
            });
        Ok(snapshot)
    }

    async fn account_rate_limits(
        &self,
        account_ids: &[String],
    ) -> AdminStoreResult<AccountRuntimeSnapshot> {
        self.cooldowns
            .account_cooldowns(account_ids)
            .await
            .map_err(|error| crate::admin_store_error("account runtime", error))
    }

    async fn active_freezes(
        &self,
    ) -> AdminStoreResult<BTreeMap<String, gateway_admin::model::accounts::AccountFreeze>> {
        self.cooldowns
            .active_freezes()
            .await
            .map_err(|error| crate::admin_store_error("account runtime", error))
    }

    async fn finish_freeze(
        &self,
        account_id: &str,
        expected: &gateway_admin::model::accounts::AccountFreeze,
        postpone_until: Option<DateTime<Utc>>,
    ) -> AdminStoreResult<bool> {
        self.cooldowns
            .finish_freeze(account_id, expected, postpone_until)
            .await
            .map_err(|error| crate::admin_store_error("account runtime", error))
    }
}

/// 与准入、选号共享同一组单机订阅和集群命名空间
pub(crate) struct RedisQueueStore {
    pub(crate) leases: RedisCredentialLeaseRepository,
    pub(crate) admissions: std::sync::Arc<super::RedisClientAdmissionRepository>,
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
impl gateway_admin::ports::plugin_resources::QueueStore for RedisQueueStore {
    async fn accounts(
        &self,
        ids: &[gateway_core::account::ProviderAccountId],
        pool: gateway_core::provider_ports::ProviderConcurrencyPool,
    ) -> Vec<QueueCounts> {
        let (waiting, active) = tokio::join!(
            self.leases.waiting_counts(ids, pool),
            self.leases.active_counts(ids, pool)
        );
        queue_counts(ids.len(), waiting, active)
    }

    async fn keys(&self, ids: &[gateway_core::policy::ClientApiKeyId]) -> Vec<QueueCounts> {
        use gateway_core::engine::admission::ClientAdmissionPort;
        let queue = self.admissions.admission_wait_queue();
        let (waiting, active) = tokio::join!(queue.depths(ids), self.admissions.active_counts(ids));
        queue_counts(ids.len(), waiting.ok(), active)
    }
}
