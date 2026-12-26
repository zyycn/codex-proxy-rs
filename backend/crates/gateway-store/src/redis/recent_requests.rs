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

// 冷启动需要读取整个窗口，分段收取大哈希给共享连接上的准入留出机会
const PEER_READ_BATCH_SIZE: usize = 8;

pub struct RedisRecentRequestRepository {
    connection: ConnectionManager,
    key: String,
    shared: Option<SharedBuckets>,
}

// 每进程每个秒桶的计数只增不减，按上次确认的累计值求差，回包丢失或旧批次迟到均幂等
const ADD_BUCKET: &str = r#"
local fields = {}
for i = 2, #ARGV, 2 do fields[#fields+1] = ARGV[i] end
local previous = redis.call('HMGET', KEYS[2], unpack(fields))
local changed = false
for i, field in ipairs(fields) do
  local delta = tonumber(ARGV[2*i+1]) - tonumber(previous[i] or '0')
  if delta > 0 then
    redis.call('HINCRBY', KEYS[1], field, delta)
    redis.call('HSET', KEYS[2], field, ARGV[2*i+1])
    changed = true
  end
end
if not changed then return 0 end
local version = redis.call('INCR', KEYS[3])
for _, key in ipairs(KEYS) do redis.call('EXPIREAT', key, ARGV[1]) end
return version
"#;

type AccountModel = (ProviderKind, String, String);

#[derive(Default)]
struct PeerBucket {
    version: u64,
    counts: Vec<(AccountModel, u64)>,
}

#[derive(Default)]
struct BucketCache {
    published: BTreeMap<u64, HashMap<Vec<u8>, u64>>,
    peers: BTreeMap<u64, PeerBucket>,
}

struct SharedBuckets {
    instance: String,
    epoch: OnceLock<u64>,
    // 串行处理本机写回和读取，避免扣除自身计数时跨过本机发布
    cache: tokio::sync::Mutex<BucketCache>,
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
            cache: Default::default(),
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
        let mut cache = shared.cache.lock().await;
        let now = origin + snapshot.elapsed.as_secs();
        let first = now.saturating_sub(RecentRequestSnapshot::WINDOW - 1);
        cache.published.retain(|&second, _| second >= first);
        cache.peers.retain(|&second, _| second >= first);
        let mut changed = BTreeMap::new();
        for window in &snapshot.windows {
            let field = serde_json::to_vec(&(&window.provider, &window.account, &window.model))
                .map_err(invalid)?;
            for &(age, count) in &window.buckets {
                let second = origin + snapshot.elapsed.saturating_sub(age).as_secs();
                if cache
                    .published
                    .get(&second)
                    .and_then(|bucket| bucket.get(&field))
                    .is_none_or(|&previous| previous < count)
                {
                    changed
                        .entry(second)
                        .or_insert_with(HashMap::new)
                        .insert(field.clone(), count);
                }
            }
        }
        // 只为有增量的字段分配副本，同秒合并且每条流水线限制总字段数
        let updates: Vec<_> = changed
            .iter()
            .flat_map(|(&second, fields)| {
                fields
                    .iter()
                    .map(move |(field, &count)| (second, field, count))
            })
            .collect();
        let mut connection = self.connection.clone();
        for chunk in updates.chunks(super::ACCOUNT_STATE_READ_CONCURRENCY) {
            let batches = || chunk.chunk_by(|a, b| a.0 == b.0);
            let mut pipeline = redis::pipe();
            for batch in batches() {
                let second = batch[0].0;
                let [total, local] = self.bucket(shared, second);
                pipeline
                    .cmd("EVAL")
                    .arg(ADD_BUCKET)
                    .arg(3)
                    .arg(&total)
                    .arg(&local)
                    .arg(self.version(second))
                    .arg(second.saturating_add(ttl.as_secs()));
                for &(_, field, value) in batch {
                    pipeline.arg(field).arg(value);
                }
            }
            let versions: Vec<u64> = pipeline
                .query_async(&mut connection)
                .await
                .map_err(unavailable)?;
            for (batch, version) in batches().zip(versions) {
                // 仅本机写入时总量与本机计数同步增加，其他实例的贡献不变
                // 他机插写、回包丢失或重放均不能跳过缺失的版本
                let bucket = cache.peers.entry(batch[0].0).or_default();
                if bucket.version.checked_add(1) == Some(version) {
                    bucket.version = version;
                }
            }
        }
        for (second, fields) in changed {
            cache.published.entry(second).or_default().extend(fields);
        }
        Ok(())
    }

    async fn peers(&self, shared: &SharedBuckets) -> Result<RecentRequestSnapshot, CoreStoreError> {
        let captured_at = SystemTime::now();
        let now = captured_at
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let mut state = shared.cache.lock().await;
        let cache = &mut state.peers;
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
        }
        for batch in changes.chunks(PEER_READ_BATCH_SIZE) {
            let mut pipeline = redis::pipe();
            for &(second, _) in batch {
                for key in self.bucket(shared, second) {
                    pipeline.cmd("HGETALL").arg(key);
                }
            }
            let rows: Vec<HashMap<Vec<u8>, u64>> = pipeline
                .query_async(&mut connection)
                .await
                .map_err(unavailable)?;
            // 两次读取间有新写入时，下一轮会发现版本前进，按整桶替换，不重复累加
            for (&(second, version), [global, local]) in batch.iter().zip(rows.as_chunks::<2>().0) {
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
