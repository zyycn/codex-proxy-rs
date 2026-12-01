//! 验证真实 Redis 快照替换、两分钟 TTL、重启恢复与损坏数据处理

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use gateway_core::account::{AccountFeedbackStats, ProviderAccountId, RecentRequestStore};
use gateway_core::engine::RecentRequestPersistence;
use gateway_core::identity::ProviderKind;
use gateway_core::lifecycle::CancellationToken;
use gateway_core::task::{DaemonTask, WorkerDaemonContext};
use gateway_store::redis::RedisRecentRequestRepository;
use redis::aio::ConnectionManager;
use uuid::Uuid;

async fn repository() -> Option<(Arc<RedisRecentRequestRepository>, ConnectionManager, String)> {
    let url = crate::support::test_env("CPR_TEST_REDIS_URL")?;
    let client = redis::Client::open(url).unwrap();
    let connection = client.get_connection_manager().await.unwrap();
    let namespace = format!("recent-requests-test-{}", Uuid::new_v4());
    let key = format!("{namespace}:scheduler:recent-requests:v1");
    Some((
        Arc::new(RedisRecentRequestRepository::new(connection.clone(), &namespace).unwrap()),
        connection,
        key,
    ))
}

#[tokio::test]
async fn background_save_replaces_snapshot_and_restores_after_restart_with_two_minute_ttl() {
    let Some((store, mut connection, key)) = repository().await else {
        return;
    };
    assert!(store.load().await.unwrap().is_none());
    let stats = Arc::new(AccountFeedbackStats::default());
    let provider = ProviderKind::new("openai").unwrap();
    let account = ProviderAccountId::new("acct_persisted").unwrap();
    for _ in 0..20 {
        let now = Instant::now();
        stats.record_request_at(&provider, &account, "model-a", now, now);
    }
    let now = Instant::now();
    stats.record_request_at(&provider, &account, "model-b", now, now);
    let persistence = RecentRequestPersistence::new(stats, store.clone());
    // 多次保存同一内存窗口仍为原值，不把快照当成增量累加
    for _ in 0..2 {
        let stopping = CancellationToken::new();
        stopping.cancel();
        persistence
            .run(WorkerDaemonContext::new(stopping))
            .await
            .unwrap();
    }
    let ttl: i64 = redis::cmd("PTTL")
        .arg(&key)
        .query_async(&mut connection)
        .await
        .unwrap();
    assert!(ttl > 115_000 && ttl <= 120_000, "TTL was {ttl}");
    let restarted = Arc::new(AccountFeedbackStats::default());
    RecentRequestPersistence::new(restarted.clone(), store.clone())
        .restore()
        .await
        .unwrap();
    assert_eq!(
        restarted.recent_requests(&provider, &account, Some("model-a")),
        20
    );
    assert_eq!(
        restarted.recent_requests(&provider, &account, Some("model-b")),
        1
    );
    // 加速 Redis 回收，验证缓存失效后启动恢复保持空窗口
    redis::cmd("PEXPIRE")
        .arg(&key)
        .arg(30)
        .query_async::<()>(&mut connection)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while store.load().await.unwrap().is_some() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let empty = Arc::new(AccountFeedbackStats::default());
    RecentRequestPersistence::new(empty.clone(), store)
        .restore()
        .await
        .unwrap();
    assert_eq!(
        empty.recent_requests(&provider, &account, Some("model-a")),
        0
    );
}

#[tokio::test]
async fn still_retained_redis_snapshot_does_not_revive_expired_requests() {
    let Some((store, mut connection, key)) = repository().await else {
        return;
    };
    let stats = AccountFeedbackStats::default();
    let provider = ProviderKind::new("openai").unwrap();
    let account = ProviderAccountId::new("acct_old").unwrap();
    let now = Instant::now();
    stats.record_request_at(&provider, &account, "model", now, now);
    let snapshot =
        stats.snapshot_recent_requests_at(now, SystemTime::now() - Duration::from_secs(65));
    store
        .save(&snapshot, Duration::from_secs(120))
        .await
        .unwrap();
    let restored = Arc::new(AccountFeedbackStats::default());
    RecentRequestPersistence::new(restored.clone(), store.clone())
        .restore()
        .await
        .unwrap();
    assert!(store.load().await.unwrap().is_some());
    assert_eq!(
        restored.recent_requests(&provider, &account, Some("model")),
        0
    );
    redis::cmd("DEL")
        .arg(&key)
        .query_async::<()>(&mut connection)
        .await
        .unwrap();
}

#[tokio::test]
async fn corrupt_snapshot_is_reported_without_installing_partial_counts() {
    let Some((store, mut connection, key)) = repository().await else {
        return;
    };
    redis::cmd("SET")
        .arg(&key)
        .arg("{broken")
        .arg("EX")
        .arg(120)
        .query_async::<()>(&mut connection)
        .await
        .unwrap();
    let stats = Arc::new(AccountFeedbackStats::default());
    assert!(
        RecentRequestPersistence::new(stats.clone(), store)
            .restore()
            .await
            .is_err()
    );
    assert_eq!(
        stats.recent_requests(
            &ProviderKind::new("openai").unwrap(),
            &ProviderAccountId::new("acct_missing").unwrap(),
            Some("model")
        ),
        0,
    );
    redis::cmd("DEL")
        .arg(&key)
        .query_async::<()>(&mut connection)
        .await
        .unwrap();
}
