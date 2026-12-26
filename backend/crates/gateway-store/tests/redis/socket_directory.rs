//! 验证集群代理物理容量、续期丢失、延迟撤销与委托核销

use gateway_core::upstream::{ProxySocketBudget, SocketDirectory};
use gateway_store::redis::{RedisClusterInstance, RedisSocketDirectory};
use redis::AsyncCommands;
use std::time::Duration;
use tokio::time::{sleep, timeout};

async fn namespace_keys(
    connection: &mut redis::aio::ConnectionManager,
    namespace: &str,
) -> Vec<String> {
    let mut keys = connection
        .scan_match::<_, String>(format!("{namespace}:*"))
        .await
        .unwrap();
    let mut matches = Vec::new();
    while let Some(key) = keys.next_item().await {
        matches.push(key.unwrap());
    }
    matches
}

#[tokio::test]
async fn shared_socket_capacity_and_one_shot_delegation_are_fenced() {
    let Some(url) = crate::support::test_env("CPR_TEST_REDIS_URL") else {
        return;
    };
    let mut connection = redis::Client::open(url)
        .unwrap()
        .get_connection_manager()
        .await
        .unwrap();
    let ns = format!("ws-test-{}", uuid::Uuid::new_v4());
    let a = RedisSocketDirectory::new(
        connection.clone(),
        &ns,
        &RedisClusterInstance::new("a", "active").unwrap(),
    )
    .unwrap();
    let b = RedisSocketDirectory::new(
        connection.clone(),
        &ns,
        &RedisClusterInstance::new("b", "active").unwrap(),
    )
    .unwrap();
    let marker = format!("{ns}:coordination:v1");
    assert!(a.acquire_proxy("proxy", 1).await.is_err());
    redis::cmd("SET")
        .arg(&marker)
        .arg("active")
        .query_async::<()>(&mut connection)
        .await
        .unwrap();

    let first = a.acquire_proxy("proxy", 0).await.unwrap().unwrap();
    assert!(b.acquire_proxy("proxy", 1).await.unwrap().is_none());
    drop(first);
    let lease = timeout(Duration::from_secs(2), async {
        loop {
            if let Some(lease) = b.acquire_proxy("proxy", 1).await.unwrap() {
                break lease;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(a.acquire_proxy("proxy", 1).await.unwrap().is_none());

    let first = a.publish("connection", "first").await.unwrap();
    let old = a.publish("connection", "old").await.unwrap();
    first.superseded();
    let current = a.publish("connection", "new").await.unwrap();
    // 迟到的普通撤销仍需校验旧代次
    drop(old);
    b.authorize("attempt", "scope").await.unwrap();
    assert!(
        a.redeem("attempt", "forged", "connection", "new")
            .await
            .is_err()
    );
    assert!(
        a.redeem("attempt", "scope", "connection", "old")
            .await
            .is_err()
    );
    a.redeem("attempt", "scope", "connection", "new")
        .await
        .unwrap();
    assert!(b.authorize("attempt", "scope").await.is_err());
    assert!(
        a.redeem("attempt", "scope", "connection", "new")
            .await
            .is_err()
    );
    b.authorize("outstanding", "scope").await.unwrap();
    connection.set::<_, _, ()>(&marker, "other").await.unwrap();
    assert!(
        a.redeem("outstanding", "scope", "connection", "new")
            .await
            .is_err()
    );
    assert!(b.authorize("next", "scope").await.is_err());
    assert!(a.publish("connection", "rejected").await.is_err());
    assert!(b.acquire_proxy("another", 1).await.is_err());
    assert!(
        a.set_gateway_address("first", Some("192.0.2.1:19081".parse().unwrap()))
            .await
            .is_err()
    );
    let owner = namespace_keys(&mut connection, &ns)
        .await
        .into_iter()
        .find(|key| key.contains(":ws:v1:owner:"))
        .unwrap();
    assert_eq!(connection.get::<_, String>(&owner).await.unwrap(), "new");
    drop(current);
    timeout(Duration::from_secs(2), async {
        while connection.exists::<_, bool>(&owner).await.unwrap() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the last registration must revoke its generation");
    timeout(Duration::from_secs(16), lease.lost())
        .await
        .expect("a changed generation must stop the physical socket");

    let keys = namespace_keys(&mut connection, &ns).await;
    redis::cmd("DEL")
        .arg(keys)
        .query_async::<()>(&mut connection)
        .await
        .unwrap();
}

#[tokio::test]
async fn gateway_addresses_are_scoped_withdrawn_and_expire_after_losing_the_owner() {
    let Some(url) = crate::support::test_env("CPR_TEST_REDIS_URL") else {
        return;
    };
    let mut connection = redis::Client::open(url)
        .unwrap()
        .get_connection_manager()
        .await
        .unwrap();
    let ns = format!("address-test-{}", uuid::Uuid::new_v4());
    let owner = RedisSocketDirectory::new(
        connection.clone(),
        &ns,
        &RedisClusterInstance::new("owner", "active").unwrap(),
    )
    .unwrap();
    let peer = RedisSocketDirectory::new(
        connection.clone(),
        &ns,
        &RedisClusterInstance::new("peer", "active").unwrap(),
    )
    .unwrap();
    let other = RedisSocketDirectory::new(
        connection.clone(),
        &format!("{ns}-other"),
        &RedisClusterInstance::new("other", "active").unwrap(),
    )
    .unwrap();
    let marker = format!("{ns}:coordination:v1");
    connection.set::<_, _, ()>(&marker, "active").await.unwrap();
    let first = "192.0.2.1:19081".parse().unwrap();
    let second = "192.0.2.1:19082".parse().unwrap();
    let ipv6 = "[2001:db8::1]:19083".parse().unwrap();
    for (instance, address) in [("first", first), ("second", second), ("third", ipv6)] {
        owner
            .set_gateway_address(instance, Some(address))
            .await
            .unwrap();
        assert_eq!(peer.gateway_address(instance).await, Some(address));
        assert_eq!(other.gateway_address(instance).await, None);
    }
    owner.set_gateway_address("first", None).await.unwrap();
    owner.set_gateway_address("third", None).await.unwrap();
    assert_eq!(peer.gateway_address("first").await, None);
    assert_eq!(peer.gateway_address("second").await, Some(second));
    let mut keys = namespace_keys(&mut connection, &ns).await;
    keys.retain(|key| key != &marker);
    assert_eq!(keys.len(), 1);
    let ttl = redis::cmd("TTL")
        .arg(&keys[0])
        .query_async::<i64>(&mut connection)
        .await
        .unwrap();
    assert!((1..=15).contains(&ttl));
    redis::cmd("PEXPIRE")
        .arg(&keys[0])
        .arg(1)
        .query_async::<()>(&mut connection)
        .await
        .unwrap();
    sleep(Duration::from_millis(10)).await;
    assert_eq!(peer.gateway_address("second").await, None);
    connection.del::<_, ()>(marker).await.unwrap();
}
