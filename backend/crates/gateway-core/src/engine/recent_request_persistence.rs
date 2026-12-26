//! 近期请求统计的启动恢复、周期快照与有界关闭刷写

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use futures::{FutureExt, future::BoxFuture};
use futures_timer::Delay;

use crate::account::{AccountFeedbackStats, RecentRequestStore};
use crate::error::{StoreError, StoreErrorKind};
use crate::task::{DaemonTask, WorkerDaemonContext, WorkerTaskError};

const FLUSH_INTERVAL: Duration = Duration::from_secs(1);
const IO_TIMEOUT: Duration = Duration::from_secs(2);
const SNAPSHOT_TTL: Duration = Duration::from_secs(120);

/// 由 Host 监督的近期负载同步任务，不重放单次请求或恢复旧健康分
pub struct RecentRequestPersistence {
    stats: Arc<AccountFeedbackStats>,
    store: Arc<dyn RecentRequestStore>,
}

impl RecentRequestPersistence {
    #[must_use]
    pub fn new(stats: Arc<AccountFeedbackStats>, store: Arc<dyn RecentRequestStore>) -> Self {
        Self { stats, store }
    }

    /// 单机仅在启动时恢复，集群持续更新独立的其他实例窗口
    pub async fn restore(&self) -> Result<(), StoreError> {
        if let Some(snapshot) = bounded(self.store.load()).await? {
            if self.store.shared() {
                self.stats.replace_peer_requests(snapshot)
            } else {
                self.stats
                    .restore_recent_requests_at(snapshot, Instant::now(), SystemTime::now())
            }
            .map_err(|error| StoreError::caused_by(StoreErrorKind::InvalidData, error))?;
        }
        Ok(())
    }

    async fn flush(&self) -> Result<(), StoreError> {
        let snapshot = self
            .stats
            .snapshot_recent_requests_at(Instant::now(), SystemTime::now());
        // 快照离开内存锁后才序列化和等待存储，慢 Redis 不占用选号锁
        bounded(self.store.save(&snapshot, SNAPSHOT_TTL)).await?;
        if self.store.shared() {
            self.restore().await?;
        }
        Ok(())
    }
}

impl DaemonTask for RecentRequestPersistence {
    fn run(&self, context: WorkerDaemonContext) -> BoxFuture<'_, Result<(), WorkerTaskError>> {
        Box::pin(async move {
            loop {
                let stopping = futures::select_biased! {
                    () = context.cancellation().cancelled().fuse() => true,
                    () = Delay::new(FLUSH_INTERVAL).fuse() => false,
                };
                self.flush().await.map_err(|error| {
                    WorkerTaskError::safe("近期请求统计保存失败").with_source(error)
                })?;
                if stopping {
                    return Ok(());
                }
                context.succeeded();
            }
        })
    }
}

async fn bounded<T>(
    operation: impl std::future::Future<Output = Result<T, StoreError>>,
) -> Result<T, StoreError> {
    let operation = operation.fuse();
    futures::pin_mut!(operation);
    futures::select_biased! {
        result = operation => result,
        () = Delay::new(IO_TIMEOUT).fuse() => Err(StoreError::new(StoreErrorKind::Unavailable)),
    }
}
