//! 原子替换单进程近期请求快照并设置过期时间

use std::time::Duration;

use futures::future::BoxFuture;
use gateway_core::account::{RecentRequestSnapshot, RecentRequestStore};
use gateway_core::error::{StoreError as CoreStoreError, StoreErrorKind};
use redis::aio::ConnectionManager;

use super::namespace;
use crate::StoreResult;

pub struct RedisRecentRequestRepository {
    connection: ConnectionManager,
    key: String,
}

impl RedisRecentRequestRepository {
    pub fn new(connection: ConnectionManager, key_namespace: &str) -> StoreResult<Self> {
        Ok(Self {
            connection,
            key: format!("{}:scheduler:recent-requests:v1", namespace(key_namespace)?),
        })
    }
}

impl RecentRequestStore for RedisRecentRequestRepository {
    fn load(&self) -> BoxFuture<'_, Result<Option<RecentRequestSnapshot>, CoreStoreError>> {
        Box::pin(async move {
            let mut connection = self.connection.clone();
            let value: Option<Vec<u8>> = redis::cmd("GET")
                .arg(&self.key)
                .query_async(&mut connection)
                .await
                .map_err(unavailable)?;
            value
                .map(|bytes| {
                    serde_json::from_slice(&bytes).map_err(|error| {
                        CoreStoreError::caused_by(StoreErrorKind::InvalidData, error)
                    })
                })
                .transpose()
        })
    }

    fn save<'a>(
        &'a self,
        snapshot: &'a RecentRequestSnapshot,
        ttl: Duration,
    ) -> BoxFuture<'a, Result<(), CoreStoreError>> {
        Box::pin(async move {
            let value = serde_json::to_vec(snapshot)
                .map_err(|error| CoreStoreError::caused_by(StoreErrorKind::InvalidData, error))?;
            let mut connection = self.connection.clone();
            redis::cmd("SET")
                .arg(&self.key)
                .arg(value)
                .arg("PX")
                .arg(u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX))
                .query_async::<()>(&mut connection)
                .await
                .map_err(unavailable)
        })
    }
}

fn unavailable(error: redis::RedisError) -> CoreStoreError {
    CoreStoreError::caused_by(StoreErrorKind::Unavailable, error)
}
