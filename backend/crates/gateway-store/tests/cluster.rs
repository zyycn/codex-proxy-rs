//! 验证跨副本部署身份、协调标记丢失时的拒绝策略与显式空库恢复

use gateway_store::{
    ClusterConfig, CoordinationStatus, RedisRecoveryError, StoreConfig, StoreError, initialize,
};
use redis::AsyncCommands;
use serde_json::json;
use url::Url;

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
    let mut database = Url::parse(&database).unwrap();
    database
        .query_pairs_mut()
        .append_pair("options", &format!("-csearch_path={schema}"));
    let redis_url = Url::parse(&redis).unwrap();
    let cluster = || config::<ClusterConfig>(&database, &redis_url);
    assert!(cluster().check().await.is_err());
    assert_rejected(cluster()).await;
    let unbound: bool =
        sqlx::query_scalar("select cluster_id is null from runtime_settings where id = 1")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert!(unbound);
    let directory = tempfile::tempdir().unwrap();
    let mut runtime: StoreConfig = config(&database, &redis_url);
    runtime.resolve_and_validate(directory.path()).unwrap();
    let (first, second) = tokio::join!(initialize(runtime.clone()), initialize(runtime.clone()));
    let first = first.unwrap();
    drop(second.unwrap());
    assert!(matches!(
        initialize(runtime.clone().with_timezone("UTC".parse().unwrap())).await,
        Err(StoreError::InvalidData {
            entity: "cluster identity",
            ..
        })
    ));

    let id = gateway_store::cluster_id().unwrap().unwrap();
    let key = format!("codex-proxy-rs-{id}:coordination:v1");
    let mut connection = redis::Client::open(redis)
        .unwrap()
        .get_connection_manager()
        .await
        .unwrap();
    let generation: String = connection.get(&key).await.unwrap();
    assert_eq!(
        cluster().check().await.unwrap(),
        CoordinationStatus::Matching
    );
    assert_eq!(connection.del::<_, u32>(&key).await.unwrap(), 1);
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
        initialize(runtime).await,
        Err(StoreError::InvalidData {
            entity: "cluster identity",
            ..
        })
    ));
    assert_eq!(
        cluster().check().await.unwrap(),
        CoordinationStatus::Missing
    );
    let other = format!("{key}:other");
    connection
        .set_ex::<_, _, ()>(&other, "active", 60)
        .await
        .unwrap();
    assert_rejected(cluster()).await;
    assert!(!connection.exists::<_, bool>(&key).await.unwrap());
    assert_eq!(connection.get::<_, String>(&other).await.unwrap(), "active");
    connection.del::<_, ()>(&other).await.unwrap();
    connection
        .set_ex::<_, _, ()>(&key, "different", 60)
        .await
        .unwrap();
    assert_eq!(
        cluster().check().await.unwrap(),
        CoordinationStatus::Mismatch
    );
    assert_rejected(cluster()).await;
    assert_eq!(
        connection.get::<_, String>(&key).await.unwrap(),
        "different"
    );
    connection.del::<_, ()>(&key).await.unwrap();

    drop(first);
    verify_empty_database(&database, redis_url, &key, &generation, &db.pool).await;
    db.close().await;
}

async fn assert_rejected(cluster: ClusterConfig) {
    assert!(matches!(
        cluster.recover_empty_redis().await,
        Err(RedisRecoveryError::Rejected(StoreError::InvalidData {
            entity: "cluster identity",
            ..
        }))
    ));
}

// 默认测试库有其他并行用例，仅在专用空逻辑库验证原子恢复，不清空任何库
async fn verify_empty_database(
    database: &Url,
    mut empty_url: Url,
    key: &str,
    generation: &str,
    pool: &sqlx::PgPool,
) {
    empty_url.set_path("/15");
    let empty = || config::<ClusterConfig>(database, &empty_url);
    let wrong_zone = || empty().with_timezone("UTC".parse().unwrap());
    assert!(wrong_zone().check().await.is_err());
    assert_rejected(wrong_zone()).await;
    let (a, b) = tokio::join!(empty().recover_empty_redis(), empty().recover_empty_redis());
    assert!(matches!(
        (a, b),
        (Ok(()), Err(RedisRecoveryError::Rejected(_)))
            | (Err(RedisRecoveryError::Rejected(_)), Ok(()))
    ));
    assert_eq!(empty().check().await.unwrap(), CoordinationStatus::Matching);
    assert_rejected(empty()).await;
    let mut recovered = redis::Client::open(empty_url.clone())
        .unwrap()
        .get_connection_manager()
        .await
        .unwrap();
    let saved: String = recovered.get(key).await.unwrap();
    let ttl: i64 = recovered.ttl(key).await.unwrap();
    recovered.del::<_, ()>(key).await.unwrap();
    assert_eq!(saved, generation);
    assert_eq!(ttl, -1);
    verify_unconfirmed_write(database, empty_url.clone(), &mut recovered, key, generation).await;

    // 首次注册已写入代次但还未确认时，只有正常启动可以继续初始化
    sqlx::query("update runtime_settings set coordination_initialized = false where id = 1")
        .execute(pool)
        .await
        .unwrap();
    assert!(empty().check().await.is_err());
    assert_rejected(empty()).await;
    assert!(!recovered.exists::<_, bool>(key).await.unwrap());
}

fn config<T: serde::de::DeserializeOwned>(database: &Url, redis: &Url) -> T {
    serde_json::from_value(json!({
        "database": config_connection(database.clone()),
        "redis": config_connection(redis.clone()),
    }))
    .unwrap()
}

// 只允许写入，模拟脚本已成功、回读却失败的情况
async fn verify_unconfirmed_write(
    database: &Url,
    mut redis: Url,
    admin: &mut redis::aio::ConnectionManager,
    key: &str,
    generation: &str,
) {
    let user = format!("recovery_{}", uuid::Uuid::new_v4().simple());
    let password = uuid::Uuid::new_v4().simple().to_string();
    redis.set_username(&user).unwrap();
    redis.set_password(Some(&password)).unwrap();
    let cluster: ClusterConfig = config(database, &redis);
    redis::cmd("ACL")
        .arg("SETUSER")
        .arg(&user)
        .arg("on")
        .arg(format!(">{password}"))
        .arg(format!("~{key}"))
        .arg("+@connection")
        .arg("+eval")
        .arg("+dbsize")
        .arg("+set")
        .query_async::<()>(admin)
        .await
        .unwrap();
    let outcome = cluster.recover_empty_redis().await;
    redis::cmd("ACL")
        .arg("DELUSER")
        .arg(&user)
        .query_async::<i64>(admin)
        .await
        .unwrap();
    let saved: Option<String> = admin.get_del(key).await.unwrap();
    assert_eq!(saved.as_deref(), Some(generation));
    assert!(matches!(outcome, Err(RedisRecoveryError::Unconfirmed(_))));
}
