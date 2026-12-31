//! 验证复用发布连接时独立的订阅流仍按顺序收到配置版本与回退通知

use futures::StreamExt;
use gateway_core::{routing::ConfigRevision, runtime::SnapshotSubscriptionPort};
use gateway_store::redis::RedisRuntimeChangeRepository;
use std::time::Duration;

#[tokio::test]
async fn snapshot_subscription_receives_successive_revisions_including_rollback() {
    let Some(url) = crate::support::test_env("CPR_TEST_REDIS_URL") else {
        return;
    };
    let client = redis::Client::open(url).unwrap();
    let publisher = client.get_connection_manager().await.unwrap();
    let repository = RedisRuntimeChangeRepository::new(
        client,
        publisher,
        &format!("runtime-{}", uuid::Uuid::new_v4().simple()),
    )
    .unwrap();
    let mut stream = repository.subscribe_snapshot_revisions().await.unwrap();
    for value in [7, 8, 3] {
        let revision = ConfigRevision::new(value).unwrap();
        repository
            .publish_snapshot_revision(revision)
            .await
            .unwrap();
        let received = tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .expect("snapshot notification");
        assert_eq!(received, Some(Ok(revision)));
    }
}
