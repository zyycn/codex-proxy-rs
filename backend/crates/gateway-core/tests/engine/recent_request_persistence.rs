//! 验证近期请求快照异步合并、慢存储隔离、关闭刷写及失败预算

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};

use futures::{channel::oneshot, future::BoxFuture};
use gateway_core::{
    account::{AccountFeedbackStats, ProviderAccountId, RecentRequestSnapshot, RecentRequestStore},
    engine::RecentRequestPersistence,
    error::{StoreError, StoreErrorKind},
    identity::ProviderKind,
    lifecycle::CancellationToken,
    task::{DaemonTask, WorkerDaemonContext},
};

#[derive(Default)]
struct MemoryStore {
    snapshot: Mutex<Option<RecentRequestSnapshot>>,
    saves: AtomicUsize,
    loads: AtomicUsize,
    started: Mutex<Option<oneshot::Sender<()>>>,
    gate: Mutex<Option<oneshot::Receiver<()>>>,
    fail: bool,
    stalled: bool,
}

impl RecentRequestStore for MemoryStore {
    fn load(&self) -> BoxFuture<'_, Result<Option<RecentRequestSnapshot>, StoreError>> {
        Box::pin(async move {
            self.loads.fetch_add(1, Ordering::SeqCst);
            if self.stalled {
                return std::future::pending().await;
            }
            Ok(self.snapshot.lock().unwrap().clone())
        })
    }

    fn save<'a>(
        &'a self,
        snapshot: &'a RecentRequestSnapshot,
        ttl: Duration,
    ) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            assert_eq!(ttl, Duration::from_secs(120));
            self.saves.fetch_add(1, Ordering::SeqCst);
            if let Some(started) = self.started.lock().unwrap().take() {
                started.send(()).unwrap();
            }
            let gate = self.gate.lock().unwrap().take();
            if let Some(gate) = gate {
                gate.await.unwrap();
            }
            if self.stalled {
                return std::future::pending().await;
            }
            if self.fail {
                return Err(StoreError::new(StoreErrorKind::Unavailable));
            }
            *self.snapshot.lock().unwrap() = Some(snapshot.clone());
            Ok(())
        })
    }
}

#[test]
fn periodic_snapshot_keeps_traffic_live_during_slow_save_and_flushes_latest_on_shutdown() {
    futures::executor::block_on(async {
        let stats = Arc::new(AccountFeedbackStats::default());
        let provider = ProviderKind::new("openai").unwrap();
        let account = ProviderAccountId::new("acct_async").unwrap();
        let (entered, entering) = oneshot::channel();
        let (release, released) = oneshot::channel();
        let store = Arc::new(MemoryStore {
            started: Mutex::new(Some(entered)),
            gate: Mutex::new(Some(released)),
            ..Default::default()
        });
        let persistence = RecentRequestPersistence::new(stats.clone(), store.clone());
        for _ in 0..100 {
            let now = Instant::now();
            stats.record_request_at(&provider, &account, "model", now, now);
        }
        assert_eq!(store.saves.load(Ordering::SeqCst), 0);
        let cancellation = CancellationToken::new();
        let context = WorkerDaemonContext::new(cancellation.clone());
        let driver = async {
            entering.await.unwrap();
            let now = Instant::now();
            stats.record_request_at(&provider, &account, "model", now, now);
            assert_eq!(
                stats.recent_requests(&provider, &account, Some("model")),
                101
            );
            assert_eq!(store.loads.load(Ordering::SeqCst), 0);
            cancellation.cancel();
            release.send(()).unwrap();
        };
        let (result, ()) = futures::join!(persistence.run(context), driver);
        result.unwrap();
        assert_eq!(store.saves.load(Ordering::SeqCst), 2);
        let restarted = Arc::new(AccountFeedbackStats::default());
        RecentRequestPersistence::new(restarted.clone(), store)
            .restore()
            .await
            .unwrap();
        assert_eq!(
            restarted.recent_requests(&provider, &account, Some("model")),
            101
        );
    });
}

#[test]
fn failed_save_preserves_memory_and_reports_failure_to_supervision() {
    futures::executor::block_on(async {
        let stats = Arc::new(AccountFeedbackStats::default());
        let provider = ProviderKind::new("openai").unwrap();
        let account = ProviderAccountId::new("acct_failed").unwrap();
        let now = Instant::now();
        stats.record_request_at(&provider, &account, "model", now, now);
        let store = Arc::new(MemoryStore {
            fail: true,
            ..Default::default()
        });
        let persistence = RecentRequestPersistence::new(stats.clone(), store.clone());
        let stopping = CancellationToken::new();
        stopping.cancel();
        assert!(
            persistence
                .run(WorkerDaemonContext::new(stopping))
                .await
                .is_err()
        );
        assert_eq!(store.saves.load(Ordering::SeqCst), 1);
        assert_eq!(stats.recent_requests(&provider, &account, Some("model")), 1);
    });
}

#[test]
fn stalled_restore_and_shutdown_have_bounded_waits() {
    futures::executor::block_on(async {
        let stats = Arc::new(AccountFeedbackStats::default());
        let store = Arc::new(MemoryStore {
            stalled: true,
            ..Default::default()
        });
        let persistence = RecentRequestPersistence::new(stats, store);
        let stopping = CancellationToken::new();
        stopping.cancel();
        let began = Instant::now();
        let (restore, save) = futures::join!(
            persistence.restore(),
            persistence.run(WorkerDaemonContext::new(stopping)),
        );
        assert!(restore.is_err());
        assert!(save.is_err());
        assert!(began.elapsed() < Duration::from_secs(4));
    });
}
