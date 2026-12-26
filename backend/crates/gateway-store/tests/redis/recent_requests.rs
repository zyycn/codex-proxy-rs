//! 验证真实 Redis 快照替换、两分钟 TTL、重启恢复与损坏数据处理

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use gateway_core::account::{
    AccountFeedbackStats, ProviderAccountId, RecentRequestSnapshot, RecentRequestStore,
    RecentRequestWindow,
};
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

#[tokio::test]
async fn shared_reader_replaces_changed_seconds_including_delayed_batches() {
    let Some((_, mut connection, key)) = repository().await else {
        return;
    };
    let namespace = key.strip_suffix(":scheduler:recent-requests:v1").unwrap();
    let store = |instance| {
        RedisRecentRequestRepository::new(connection.clone(), namespace)
            .unwrap()
            .with_cluster_instance(Some(instance))
    };
    let writer = store("publisher");
    let reader = store("reader");
    let ttl = Duration::from_secs(120);
    let mut snapshot = RecentRequestSnapshot {
        captured_at: SystemTime::now(),
        elapsed: Duration::from_secs(30),
        windows: (0..257)
            .map(|id| RecentRequestWindow {
                provider: ProviderKind::new("openai").unwrap(),
                account: format!("account_{id}"),
                model: "model".into(),
                buckets: vec![(Duration::from_secs(18), 1), (Duration::from_secs(3), 1)],
            })
            .collect(),
    };
    writer.save(&snapshot, ttl).await.unwrap();
    for expected in [514, 518, 518] {
        let peers = reader.load().await.unwrap().unwrap();
        assert_eq!(peers.windows.len(), 257);
        assert_eq!(
            peers
                .windows
                .iter()
                .flat_map(|w| &w.buckets)
                .map(|(_, count)| count)
                .sum::<u64>(),
            expected
        );
        assert!(writer.load().await.unwrap().unwrap().windows.is_empty());
        snapshot.windows[0].buckets[0].1 = 5;
        writer.save(&snapshot, ttl).await.unwrap();
    }
    let keys = redis::cmd("KEYS")
        .arg(format!("{key}:*"))
        .query_async::<Vec<String>>(&mut connection)
        .await
        .unwrap();
    redis::cmd("DEL")
        .arg(keys)
        .query_async::<()>(&mut connection)
        .await
        .unwrap();
    assert!(reader.load().await.unwrap().unwrap().windows.is_empty());
}

#[tokio::test]
async fn local_publications_preserve_peer_counts_and_detect_interleaved_updates() {
    let Some((_, mut connection, key)) = repository().await else {
        return;
    };
    let namespace = key.strip_suffix(":scheduler:recent-requests:v1").unwrap();
    let store = |instance| {
        RedisRecentRequestRepository::new(connection.clone(), namespace)
            .unwrap()
            .with_cluster_instance(Some(instance))
    };
    let local = store("local");
    let peer = store("peer");
    let ttl = Duration::from_secs(120);
    let captured_at = SystemTime::now();
    let snapshot = |count| RecentRequestSnapshot {
        captured_at,
        elapsed: Duration::from_secs(30),
        windows: vec![RecentRequestWindow {
            provider: ProviderKind::new("openai").unwrap(),
            account: "shared".into(),
            model: "model".into(),
            buckets: (1..=17)
                .map(|age| (Duration::from_secs(age), count))
                .collect(),
        }],
    };
    async fn check(store: &RedisRecentRequestRepository, expected: u64) {
        let snapshot = store.load().await.unwrap().unwrap();
        assert_eq!(snapshot.windows.len(), 1);
        let buckets = &snapshot.windows[0].buckets;
        assert_eq!(buckets.len(), 17);
        assert!(buckets.iter().all(|&(_, count)| count == expected));
    }

    local.save(&snapshot(1), ttl).await.unwrap();
    assert!(local.load().await.unwrap().unwrap().windows.is_empty());
    peer.save(&snapshot(2), ttl).await.unwrap();
    check(&local, 2).await;
    // 本机连续更新同一批旧秒桶，其他实例的贡献不变
    local.save(&snapshot(3), ttl).await.unwrap();
    check(&local, 2).await;
    // 两次读取之间先有他机发布，本机写入不能掩盖该增量
    peer.save(&snapshot(4), ttl).await.unwrap();
    local.save(&snapshot(5), ttl).await.unwrap();
    check(&local, 4).await;
    check(&peer, 5).await;
    // 同实例丢失回执后重放，仍能恢复其他实例的计数
    let replay = store("local");
    replay.save(&snapshot(5), ttl).await.unwrap();
    check(&replay, 4).await;
    check(&store("fresh"), 9).await;

    let keys = redis::cmd("KEYS")
        .arg(format!("{key}:*"))
        .query_async::<Vec<String>>(&mut connection)
        .await
        .unwrap();
    redis::cmd("DEL")
        .arg(keys)
        .query_async::<()>(&mut connection)
        .await
        .unwrap();
}

#[tokio::test]
async fn shared_buckets_merge_gateways_without_recounting_cached_peers_or_replayed_writes() {
    let Some((_, mut connection, key)) = repository().await else {
        return;
    };
    let namespace = key.strip_suffix(":scheduler:recent-requests:v1").unwrap();
    let store = |instance| {
        Arc::new(
            RedisRecentRequestRepository::new(connection.clone(), namespace)
                .unwrap()
                .with_cluster_instance(Some(instance)),
        )
    };
    let provider = ProviderKind::new("openai").unwrap();
    let account = ProviderAccountId::new("acct_shared").unwrap();
    let left = Arc::new(AccountFeedbackStats::default());
    let right = Arc::new(AccountFeedbackStats::default());
    let record = |stats: &AccountFeedbackStats, model: &str| {
        let now = Instant::now();
        stats.record_request_at(&provider, &account, model, now, now);
    };
    record(&left, "model-a");
    let first = left.snapshot_recent_requests_at(Instant::now(), SystemTime::now());
    record(&left, "model-a");
    record(&right, "model-a");
    record(&right, "model-b");
    let one = RecentRequestPersistence::new(left.clone(), store("one"));
    let two = RecentRequestPersistence::new(right.clone(), store("two"));
    for _ in 0..2 {
        let stop = CancellationToken::new();
        stop.cancel();
        let (saved_one, saved_two) = tokio::join!(
            one.run(WorkerDaemonContext::new(stop.clone())),
            two.run(WorkerDaemonContext::new(stop))
        );
        saved_one.unwrap();
        saved_two.unwrap();
        // 同实例迟到的旧批次和已写入但未收到回执的重试均不能叠加
        store("one")
            .save(&first, Duration::from_secs(120))
            .await
            .unwrap();
    }
    record(&right, "model-a");
    let stop = CancellationToken::new();
    stop.cancel();
    two.run(WorkerDaemonContext::new(stop)).await.unwrap();
    one.restore().await.unwrap();
    let new = Arc::new(AccountFeedbackStats::default());
    RecentRequestPersistence::new(new.clone(), store("three"))
        .restore()
        .await
        .unwrap();
    for stats in [left, right, new] {
        assert_eq!(
            stats.recent_requests(&provider, &account, Some("model-a")),
            4
        );
        assert_eq!(
            stats.recent_requests(&provider, &account, Some("model-b")),
            1
        );
    }
    let keys = redis::cmd("KEYS")
        .arg(format!("{key}:*"))
        .query_async::<Vec<String>>(&mut connection)
        .await
        .unwrap();
    assert!(!keys.is_empty());
    for bucket in &keys {
        let ttl = redis::cmd("TTL")
            .arg(bucket)
            .query_async::<i64>(&mut connection)
            .await
            .unwrap();
        assert!((1..=120).contains(&ttl));
    }
    redis::cmd("DEL")
        .arg(keys)
        .query_async::<()>(&mut connection)
        .await
        .unwrap();
}
