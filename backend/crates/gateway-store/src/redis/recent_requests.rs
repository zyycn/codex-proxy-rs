//! 单机保存近期请求快照，集群按实例、账号和模型累加共享秒桶

use std::{
    collections::{BTreeMap, HashMap},
    sync::OnceLock,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use futures::future::BoxFuture;
use gateway_core::account::{RecentRequestSnapshot, RecentRequestStore, RecentRequestWindow};
use gateway_core::error::{StoreError as CoreStoreError, StoreErrorKind};
use gateway_core::identity::ProviderKind;
use redis::aio::ConnectionManager;

use super::namespace;
use crate::StoreResult;

pub struct RedisRecentRequestRepository {
    connection: ConnectionManager,
    key: String,
    shared: Option<SharedBuckets>,
}

// 每进程每个秒桶的计数只增不减，按上次确认的累计值求差，回包丢失或旧批次迟到均幂等
const ADD_BUCKET: &str = r#"
local changed = false
for i = 2, #ARGV, 2 do
  local previous = tonumber(redis.call('HGET', KEYS[2], ARGV[i]) or '0')
  local current = tonumber(ARGV[i+1])
  if current > previous then
    redis.call('HINCRBY', KEYS[1], ARGV[i], current - previous)
    redis.call('HSET', KEYS[2], ARGV[i], current)
    changed = true
  end
end
if changed then
  redis.call('INCR', KEYS[3])
  for _, key in ipairs(KEYS) do redis.call('EXPIREAT', key, ARGV[1]) end
end
return 1
"#;

type Published = HashMap<(u64, Vec<u8>), u64>;

type AccountModel = (ProviderKind, String, String);

struct PeerBucket {
    version: u64,
    counts: Vec<(AccountModel, u64)>,
}

struct SharedBuckets {
    instance: String,
    epoch: OnceLock<u64>,
    published: tokio::sync::Mutex<Published>,
    peers: tokio::sync::Mutex<BTreeMap<u64, PeerBucket>>,
}

impl RedisRecentRequestRepository {
    pub fn new(connection: ConnectionManager, key_namespace: &str) -> StoreResult<Self> {
        Ok(Self {
            connection,
            key: format!("{}:scheduler:recent-requests:v1", namespace(key_namespace)?),
            shared: None,
        })
    }

    #[must_use]
    pub fn with_cluster_instance(mut self, instance: Option<&str>) -> Self {
        self.shared = instance.map(|instance| SharedBuckets {
            instance: instance.to_owned(),
            epoch: OnceLock::new(),
            published: Default::default(),
            peers: Default::default(),
        });
        self
    }

    fn bucket(&self, shared: &SharedBuckets, second: u64) -> [String; 2] {
        let total = format!("{}:{{{second}}}", self.key);
        let local = format!("{total}:{}", shared.instance);
        [total, local]
    }

    fn version(&self, second: u64) -> String {
        format!("{}:version:{{{second}}}", self.key)
    }

    async fn publish(
        &self,
        shared: &SharedBuckets,
        snapshot: &RecentRequestSnapshot,
        ttl: Duration,
    ) -> Result<(), CoreStoreError> {
        let origin = *shared.epoch.get_or_init(|| {
            snapshot
                .captured_at
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .saturating_sub(snapshot.elapsed)
                .as_secs()
        });
        let mut published = shared.published.lock().await;
        let mut current = Published::new();
        let mut connection = self.connection.clone();
        let mut pipeline = redis::pipe();
        for window in &snapshot.windows {
            let field = serde_json::to_vec(&(&window.provider, &window.account, &window.model))
                .map_err(invalid)?;
            for &(age, count) in &window.buckets {
                let second = origin + snapshot.elapsed.saturating_sub(age).as_secs();
                current.insert((second, field.clone()), count);
            }
        }
        // 同秒增量合并执行，限制单个脚本和流水线的工作量
        let mut changed = BTreeMap::new();
        for (entry, &count) in &current {
            if published
                .get(entry)
                .is_none_or(|previous| *previous < count)
            {
                changed
                    .entry(entry.0)
                    .or_insert_with(Vec::new)
                    .push((&entry.1, count));
            }
        }
        let mut pending = 0;
        for (second, deltas) in changed {
            let [total, local] = self.bucket(shared, second);
            for batch in deltas.chunks(super::ACCOUNT_STATE_READ_CONCURRENCY) {
                pipeline
                    .cmd("EVAL")
                    .arg(ADD_BUCKET)
                    .arg(3)
                    .arg(&total)
                    .arg(&local)
                    .arg(self.version(second))
                    .arg(second.saturating_add(ttl.as_secs()));
                for (field, value) in batch {
                    pipeline.arg(*field).arg(*value);
                }
                pipeline.ignore();
                pending += batch.len();
                if pending >= super::ACCOUNT_STATE_READ_CONCURRENCY {
                    pipeline
                        .query_async::<()>(&mut connection)
                        .await
                        .map_err(unavailable)?;
                    pipeline.clear();
                    pending = 0;
                }
            }
        }
        if !pipeline.is_empty() {
            pipeline
                .query_async::<()>(&mut connection)
                .await
                .map_err(unavailable)?;
        }
        *published = current;
        Ok(())
    }

    async fn peers(&self, shared: &SharedBuckets) -> Result<RecentRequestSnapshot, CoreStoreError> {
        let captured_at = SystemTime::now();
        let now = captured_at
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let mut cache = shared.peers.lock().await;
        let mut connection = self.connection.clone();
        // 晚到的增量也会改变旧秒桶，不能仅凭时间跳过上一次读过的秒
        let first = now.saturating_sub(RecentRequestSnapshot::WINDOW - 1);
        let versions: Vec<Option<u64>> = redis::cmd("MGET")
            .arg(
                (first..=now)
                    .map(|second| self.version(second))
                    .collect::<Vec<_>>(),
            )
            .query_async(&mut connection)
            .await
            .map_err(unavailable)?;
        cache.retain(|&second, _| (first..=now).contains(&second));
        let mut changes = Vec::new();
        let mut pipeline = redis::pipe();
        for (second, version) in (first..=now).zip(versions) {
            let Some(version) = version else {
                cache.remove(&second);
                continue;
            };
            if cache
                .get(&second)
                .is_some_and(|bucket| bucket.version == version)
            {
                continue;
            }
            changes.push((second, version));
            for key in self.bucket(shared, second) {
                pipeline.cmd("HGETALL").arg(key);
            }
        }
        if !pipeline.is_empty() {
            let rows: Vec<HashMap<Vec<u8>, u64>> = pipeline
                .query_async(&mut connection)
                .await
                .map_err(unavailable)?;
            // 两次读取间有新写入时，下一轮会发现版本前进，按整桶替换，不重复累加
            for ((second, version), [global, local]) in
                changes.into_iter().zip(rows.as_chunks::<2>().0)
            {
                let mut counts = Vec::with_capacity(global.len());
                for (field, total) in global {
                    let other = total.saturating_sub(local.get(field).copied().unwrap_or_default());
                    if other > 0 {
                        counts.push((serde_json::from_slice(field).map_err(invalid)?, other));
                    }
                }
                cache.insert(second, PeerBucket { version, counts });
            }
        }
        let mut counts = HashMap::<&AccountModel, Vec<(Duration, u64)>>::new();
        for (&second, bucket) in cache.iter().rev() {
            for (model, count) in &bucket.counts {
                counts
                    .entry(model)
                    .or_default()
                    .push((Duration::from_secs(now - second), *count));
            }
        }
        let windows = counts
            .into_iter()
            .map(
                |((provider, account, model), buckets)| RecentRequestWindow {
                    provider: provider.clone(),
                    account: account.clone(),
                    model: model.clone(),
                    buckets,
                },
            )
            .collect();
        Ok(RecentRequestSnapshot {
            captured_at,
            windows,
            elapsed: Duration::ZERO,
        })
    }
}

impl RecentRequestStore for RedisRecentRequestRepository {
    fn shared(&self) -> bool {
        self.shared.is_some()
    }

    fn load(&self) -> BoxFuture<'_, Result<Option<RecentRequestSnapshot>, CoreStoreError>> {
        Box::pin(async move {
            if let Some(shared) = &self.shared {
                return self.peers(shared).await.map(Some);
            }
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
            if let Some(shared) = &self.shared {
                return self.publish(shared, snapshot, ttl).await;
            }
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

fn invalid(error: serde_json::Error) -> CoreStoreError {
    CoreStoreError::caused_by(StoreErrorKind::InvalidData, error)
}

fn unavailable(error: redis::RedisError) -> CoreStoreError {
    CoreStoreError::caused_by(StoreErrorKind::Unavailable, error)
}
