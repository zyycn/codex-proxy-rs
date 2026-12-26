//! 使用独立进程设置部署身份，验证跨副本一致性与协调状态丢失后的拒绝策略

use gateway_store::{StoreConfig, StoreError, initialize};
use serde_json::json;

use crate::support::{config_connection, test_env};

#[tokio::test]
async fn replicas_require_consistent_timezone_and_coordination_state() {
    let (Some(database), Some(redis)) = (
        test_env("CPR_TEST_DATABASE_URL"),
        test_env("CPR_TEST_REDIS_URL"),
    ) else {
        return;
    };
    if std::env::var_os("CPR_TEST_CLUSTER_CHILD").is_none() {
        // 并行执行的其他用例仍然使用单机配置
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "cluster::replicas_require_consistent_timezone_and_coordination_state",
            ])
            .env("CPR_TEST_CLUSTER_CHILD", "1")
            .env("CPR_CLUSTER_ID", format!("test-{}", uuid::Uuid::new_v4()))
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }

    let db = crate::postgres::TestDatabase::create("binding")
        .await
        .unwrap();
    let schema: String = sqlx::query_scalar("select current_schema()")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let mut database = url::Url::parse(&database).unwrap();
    database
        .query_pairs_mut()
        .append_pair("options", &format!("-csearch_path={schema}"));
    let mut config: StoreConfig = serde_json::from_value(json!({
        "database": config_connection(database),
        "redis": config_connection(url::Url::parse(&redis).unwrap()),
    }))
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    config.resolve_and_validate(directory.path()).unwrap();
    let (first, second) = tokio::join!(initialize(config.clone()), initialize(config.clone()));
    let first = first.unwrap();
    drop(second.unwrap());
    assert!(matches!(
        initialize(config.clone().with_timezone("UTC".parse().unwrap())).await,
        Err(StoreError::InvalidData {
            entity: "cluster identity",
            ..
        })
    ));

    let id = gateway_store::cluster_id().unwrap().unwrap();
    let mut connection = redis::Client::open(redis)
        .unwrap()
        .get_connection_manager()
        .await
        .unwrap();
    let deleted = redis::cmd("DEL")
        .arg(format!("codex-proxy-rs-{id}:coordination:v1"))
        .query_async::<u32>(&mut connection)
        .await
        .unwrap();
    assert_eq!(deleted, 1);
    let probe = first
        .health_probes()
        .into_iter()
        .find(|p| p.name() == "redis")
        .unwrap();
    assert!(matches!(
        probe.check().await,
        gateway_core::health::HealthState::Unhealthy(_)
    ));
    assert!(matches!(
        initialize(config).await,
        Err(StoreError::InvalidData {
            entity: "cluster identity",
            ..
        })
    ));
    drop(first);
    db.close().await;
}
