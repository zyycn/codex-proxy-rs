//! 验证运行时快照读取当前 Key 策略并保护密钥诊断输出

use gateway_core::policy::{ClientApiKeyId, PlaintextClientApiKey, RateLimits};
use gateway_store::postgres::{
    ClientApiKeySnapshot, PgRuntimeSnapshotRepository, RuntimeSnapshotRepository,
};

use super::TestDatabase;

#[tokio::test]
async fn revision_readers_share_only_a_query_started_after_they_arrived() {
    use gateway_core::routing::snapshot::SnapshotStorePort;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let Some(database) = TestDatabase::create("revision_readers").await else {
        return;
    };
    let leases = Arc::new(AtomicUsize::new(0));
    let observed = leases.clone();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .before_acquire(move |_, _| {
            observed.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(true) })
        })
        .connect_with((*database.pool.connect_options()).clone())
        .await
        .unwrap();
    let repo = PgRuntimeSnapshotRepository::new(pool.clone());
    let read = || SnapshotStorePort::current_config_revision(&repo);
    assert_eq!(read().await.unwrap().get(), 1);

    // 占用唯一连接，再取消最早进入的请求，后来者应选出新的读取者
    let connection = pool.acquire().await.unwrap();
    leases.store(0, Ordering::SeqCst);
    let mut first = read();
    assert!(futures::poll!(&mut first).is_pending());
    let mut waiting = futures::future::join_all((0..64).map(|_| read()));
    assert!(futures::poll!(&mut waiting).is_pending());
    sqlx::query("update runtime_settings set config_revision = 2 where id = 1")
        .execute(&database.pool)
        .await
        .unwrap();
    drop(first);
    drop(connection);
    for result in waiting.await {
        assert_eq!(result.unwrap().get(), 2);
    }
    assert_eq!(leases.load(Ordering::SeqCst), 1);

    sqlx::query("update runtime_settings set config_revision = 3 where id = 1")
        .execute(&database.pool)
        .await
        .unwrap();
    assert_eq!(read().await.unwrap().get(), 3);
    assert_eq!(leases.load(Ordering::SeqCst), 2);

    // 等待连接时合并的后来者仍然看到 SQL 发出前已提交的变更
    let connection = pool.acquire().await.unwrap();
    leases.store(0, Ordering::SeqCst);
    let mut first = read();
    assert!(futures::poll!(&mut first).is_pending());
    let mut second = read();
    assert!(futures::poll!(&mut second).is_pending());
    sqlx::query("update runtime_settings set config_revision = 4 where id = 1")
        .execute(&database.pool)
        .await
        .unwrap();
    drop(connection);
    let (left, right) = futures::join!(first, second);
    assert_eq!(left.unwrap().get(), 4);
    assert_eq!(right.unwrap().get(), 4);
    assert_eq!(leases.load(Ordering::SeqCst), 1);
    pool.close().await;
    database.close().await;
}

#[tokio::test]
async fn blocked_revision_readers_time_out_together_and_recheck_after_recovery() {
    use gateway_core::routing::snapshot::SnapshotStorePort;
    use std::time::Duration;

    let Some(database) = TestDatabase::create("revision_timeout").await else {
        return;
    };
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .acquire_timeout(Duration::from_millis(500))
        .connect_with((*database.pool.connect_options()).clone())
        .await
        .unwrap();
    let repo = PgRuntimeSnapshotRepository::new(pool.clone());
    let read = || SnapshotStorePort::current_config_revision(&repo);
    assert_eq!(read().await.unwrap().get(), 1);
    let mut blocker = database.pool.begin().await.unwrap();
    sqlx::query("lock table runtime_settings in access exclusive mode")
        .execute(&mut *blocker)
        .await
        .unwrap();
    sqlx::query("update runtime_settings set config_revision = 2 where id = 1")
        .execute(&mut *blocker)
        .await
        .unwrap();
    let blocked = futures::future::join_all((0..32).map(|_| read()));
    let results = tokio::time::timeout(Duration::from_secs(3), blocked)
        .await
        .expect("readers must not wait for the database lock to clear");
    assert!(results.iter().all(Result::is_err));
    // 一次请求负责确认恢复，其他请求不重复消耗超时预算，取消后可由后来者接管
    let mut probe = read();
    assert!(futures::poll!(&mut probe).is_pending());
    for _ in 0..32 {
        assert!(matches!(
            futures::poll!(read()),
            std::task::Poll::Ready(Err(_))
        ));
    }
    drop(probe);
    blocker.commit().await.unwrap();
    assert_eq!(read().await.unwrap().get(), 2);
    pool.close().await;
    database.close().await;
}

#[test]
fn client_key_snapshot_debug_redacts_plaintext_key() {
    let policy = ClientApiKeySnapshot {
        validity: Default::default(),
        peer_sharing: Default::default(),
        name_snapshot: None,
        request_profiles: Default::default(),
        id: ClientApiKeyId::new("key-1").expect("client key ID"),
        plaintext_key: PlaintextClientApiKey::new("sk_snapshot_secret").expect("plaintext key"),
        group_ids: Vec::new(),
        limits: RateLimits {
            max_concurrency: 3,
            requests_per_minute: 60,
        },
    };
    assert!(!format!("{policy:?}").contains("sk_snapshot_secret"));
}

#[tokio::test]
async fn runtime_snapshot_loads_enabled_plaintext_key_without_debug_exposure() {
    let Some(database) = TestDatabase::create("client_snapshot").await else {
        return;
    };
    let plaintext = format!("sk_{}", "s".repeat(43));
    sqlx::query(
        "insert into client_api_keys (
           id, name, key, enabled, max_concurrency, requests_per_minute, created_at, updated_at
         ) values ('key_snapshot', 'snapshot', $1, true, 2, 60, now(), now())",
    )
    .bind(&plaintext)
    .execute(&database.pool)
    .await
    .expect("seed client API key");
    let snapshot = PgRuntimeSnapshotRepository::new(database.pool.clone())
        .load_runtime_snapshot()
        .await
        .expect("load runtime snapshot");
    assert_eq!(snapshot.client_api_keys.len(), 1);
    assert_eq!(
        snapshot.client_api_keys[0].name_snapshot.as_deref(),
        Some("snapshot")
    );
    assert!(snapshot.client_api_keys[0].group_ids.is_empty());
    assert_eq!(snapshot.client_api_keys[0].limits.max_concurrency, 2);
    assert_eq!(snapshot.client_api_keys[0].limits.requests_per_minute, 60);
    assert_eq!(
        snapshot.client_api_keys[0].plaintext_key.expose_for_auth(),
        plaintext
    );
    assert!(!format!("{snapshot:?}").contains(&plaintext));
    database.close().await;
}

#[tokio::test]
async fn full_revision_backlog_rejects_excess_and_releases_cancelled_readers() {
    use gateway_core::{concurrency::MAX_TOTAL_WAITING, routing::snapshot::SnapshotStorePort};
    let Some(database) = TestDatabase::create("revision_backlog").await else {
        return;
    };
    // 占满连接池，避免首个读取在队列填满前完成
    let mut held = Vec::new();
    for _ in 0..database.pool.options().get_max_connections() {
        held.push(database.pool.acquire().await.unwrap());
    }
    let repo = PgRuntimeSnapshotRepository::new(database.pool.clone());
    let read = || SnapshotStorePort::current_config_revision(&repo);
    let mut waiting = Vec::new();
    for _ in 0..MAX_TOTAL_WAITING {
        let mut pending = read();
        assert!(futures::poll!(&mut pending).is_pending());
        waiting.push(pending);
    }
    assert!(matches!(
        futures::poll!(read()),
        std::task::Poll::Ready(Err(_))
    ));
    drop(waiting.pop());
    let mut replacement = read();
    assert!(futures::poll!(&mut replacement).is_pending());
    drop(waiting);
    drop(held);
    assert_eq!(replacement.await.unwrap().get(), 1);
    database.close().await;
}
