//! 验证 Redis 准入的参数边界、并发容量与租约恢复

use std::time::Duration;

use chrono::{DateTime, Utc};
use gateway_store::redis::{
    ClientAdmissionDecision, ClientAdmissionLimits, ClientAdmissionRecentRequest,
    ClientAdmissionRejection, ClientAdmissionRepository, ClientAdmissionRequest,
    ClientAdmissionRestore, ClientAdmissionRestoreResult, ClientAdmissionRunningRequest,
    RedisClientAdmissionRepository, RedisClusterInstance,
};
use redis::aio::ConnectionManager;
use uuid::Uuid;

#[test]
fn client_admission_rejects_zero_ttl() {
    for ttl in [Duration::ZERO, Duration::from_nanos(999_999)] {
        assert!(
            admission_request("request-1", "key-1", ttl)
                .validate()
                .is_err()
        );
    }
    admission_request("request-1", "key-1", Duration::from_millis(1))
        .validate()
        .unwrap();
}

#[tokio::test]
async fn submillisecond_grant_cannot_consume_rpm_without_a_live_slot() {
    for shared in [false, true] {
        let Some((repo, mut redis, namespace)) = (if shared {
            shared_repository().await
        } else {
            repository().await
        }) else {
            return;
        };
        let mut request = admission_request("short", "key", Duration::from_micros(999));
        request.limits.max_concurrency = 1;
        request.limits.requests_per_minute = 1;
        assert!(repo.admit_client_request(&request).await.is_err());
        request.model_request_id = "next".to_owned();
        request.lease_ttl = Duration::from_secs(30);
        assert_eq!(
            repo.admit_client_request(&request).await.unwrap(),
            ClientAdmissionDecision::Granted
        );
        delete_namespace_keys(&mut redis, &namespace).await;
    }
}

#[tokio::test]
async fn configured_limits_above_lua_integer_precision_allow_requests() {
    let Some((repository, mut connection, namespace)) = repository().await else {
        return;
    };
    let mut request = admission_request("req_large_limits", "key-1", Duration::from_secs(30));
    request.limits.max_concurrency = 1_u64 << 53;
    request.limits.requests_per_minute = i64::MAX as u64;
    assert_eq!(
        repository.admit_client_request(&request).await.unwrap(),
        ClientAdmissionDecision::Granted
    );
    delete_namespace_keys(&mut connection, &namespace).await;
}

#[test]
fn client_admission_restore_rejects_duplicate_request_ids() {
    let started_at = Utc::now();
    let recovery = ClientAdmissionRestore {
        client_api_key_ref: "key-1".to_owned(),
        recent_requests: vec![
            recent_request("request-1", started_at),
            recent_request("request-1", started_at),
        ],
        running_requests: Vec::new(),
    };
    assert!(recovery.validate().is_err());
}

#[tokio::test]
async fn buffered_release_wakes_the_key_head_only_after_redis_removes_the_lease() {
    use std::{sync::Arc, time::Instant};

    use futures::FutureExt;
    use gateway_admin::{model::observability::QueueCounts, ports::store::QueueStore};
    use gateway_core::{
        engine::{ModelRequestId, admission::ClientAdmissionPort},
        lifecycle::CancellationToken,
        policy::ClientApiKeyId,
        task::{DaemonTask, WorkerDaemonContext},
    };
    use gateway_store::redis::BufferedClientAdmissionPort;

    let Some((repository, mut connection, namespace)) = repository().await else {
        return;
    };
    let key = ClientApiKeyId::new("key_wake").unwrap();
    let id = ModelRequestId::new("req_wake").unwrap();
    let mut request = admission_request(id.as_str(), key.as_str(), Duration::from_secs(30));
    request.limits.max_concurrency = 1;
    assert_eq!(
        repository.admit_client_request(&request).await.unwrap(),
        ClientAdmissionDecision::Granted
    );
    let repository = Arc::new(repository);
    let (buffer, writer) = BufferedClientAdmissionPort::new(
        repository.clone(),
        Arc::new(crate::RecordingDiagnostics::default()),
    );
    let head = buffer
        .admission_wait_queue()
        .enqueue(
            std::slice::from_ref(&key),
            1,
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap();
    assert!(buffer.release(&key, &id).await.unwrap());
    let queues = gateway_store::redis::RedisQueueStore::new(
        gateway_store::redis::RedisCredentialLeaseRepository::new(connection.clone(), &namespace)
            .unwrap(),
        repository.clone(),
    );
    let ids = std::slice::from_ref(&key);
    assert_eq!(
        queues.keys(ids).await,
        [QueueCounts {
            waiting: Some(1),
            in_flight: Some(1)
        }]
    );
    assert!(head.retry().now_or_never().is_none());
    request.model_request_id = "req_next".to_owned();
    assert_eq!(
        repository.admit_client_request(&request).await.unwrap(),
        ClientAdmissionDecision::Rejected(ClientAdmissionRejection::ConcurrencyLimited)
    );

    let stop = CancellationToken::new();
    stop.cancel();
    writer.run(WorkerDaemonContext::new(stop)).await.unwrap();
    assert_eq!(head.retry().now_or_never(), Some(Ok(())));
    assert_eq!(
        queues.keys(ids).await,
        [QueueCounts {
            waiting: Some(1),
            in_flight: Some(0)
        }]
    );
    assert!(!repository.release(&key, &id).await.unwrap());
    assert!(head.retry().now_or_never().is_none());
    assert_eq!(
        repository.admit_client_request(&request).await.unwrap(),
        ClientAdmissionDecision::Granted
    );
    delete_namespace_keys(&mut connection, &namespace).await;
}

#[tokio::test]
async fn maintained_admission_survives_initial_ttl_without_consuming_rpm() {
    use gateway_core::{
        engine::{ModelRequestId, admission::ClientAdmissionPort},
        lifecycle::CancellationToken,
        policy::ClientApiKeyId,
    };
    let Some((repository, mut connection, namespace)) = repository().await else {
        return;
    };
    let first = admission_request("req_long", "key-long", Duration::from_secs(1));
    assert_eq!(
        repository.admit_client_request(&first).await.unwrap(),
        ClientAdmissionDecision::Granted
    );
    let cancellation = CancellationToken::new();
    let renewal = repository.maintain(
        &ClientApiKeyId::new("key-long").unwrap(),
        &ModelRequestId::new("req_long").unwrap(),
        Default::default(),
        Some(first.lease_ttl),
        cancellation.clone(),
    );
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    assert!(!cancellation.is_cancelled());
    let keys = namespace_keys(&mut connection, &namespace).await;
    assert_eq!(
        zcard(&mut connection, key_with_suffix(&keys, ":requests")).await,
        1
    );
    let mut next = admission_request("request-next", "key-long", Duration::from_secs(1));
    next.limits.max_concurrency = 1;
    assert_eq!(
        repository.admit_client_request(&next).await.unwrap(),
        ClientAdmissionDecision::Rejected(ClientAdmissionRejection::ConcurrencyLimited)
    );
    drop(renewal);
    repository
        .release_client_request("key-long", "req_long")
        .await
        .unwrap();
    assert_eq!(
        repository.admit_client_request(&next).await.unwrap(),
        ClientAdmissionDecision::Granted
    );
    delete_namespace_keys(&mut connection, &namespace).await;
}

#[tokio::test]
async fn explicit_deadline_releases_capacity_without_becoming_cancellation() {
    use gateway_core::{
        engine::{ModelRequestId, admission::ClientAdmissionPort},
        lifecycle::CancellationToken,
        policy::ClientApiKeyId,
    };
    let Some((repository, mut connection, namespace)) = repository().await else {
        return;
    };
    // 初始租约长于等待上限，确保容量由显式截止释放，而非原始 TTL 自然到期
    let first = admission_request("req_timed", "key-timed", Duration::from_secs(30));
    assert_eq!(
        repository.admit_client_request(&first).await.unwrap(),
        ClientAdmissionDecision::Granted
    );
    let cancellation = CancellationToken::new();
    let renewal = repository.maintain(
        &ClientApiKeyId::new("key-timed").unwrap(),
        &ModelRequestId::new("req_timed").unwrap(),
        (std::time::SystemTime::now() + Duration::from_millis(300)).into(),
        None,
        cancellation.clone(),
    );
    let mut next = admission_request("req_next", "key-timed", Duration::from_secs(1));
    next.limits.max_concurrency = 1;
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match repository.admit_client_request(&next).await.unwrap() {
                ClientAdmissionDecision::Granted => break,
                ClientAdmissionDecision::Rejected(ClientAdmissionRejection::ConcurrencyLimited) => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                decision => panic!("unexpected admission decision: {decision:?}"),
            }
        }
    })
    .await
    .expect("explicit deadline releases admission capacity");
    assert!(!cancellation.is_cancelled());
    drop(renewal);
    delete_namespace_keys(&mut connection, &namespace).await;
}

#[tokio::test]
async fn maintaining_missing_admission_cancels_without_recreating_it() {
    use gateway_core::{
        engine::{ModelRequestId, admission::ClientAdmissionPort},
        lifecycle::CancellationToken,
        policy::ClientApiKeyId,
    };
    let Some((repository, mut connection, namespace)) = repository().await else {
        return;
    };
    let cancellation = CancellationToken::new();
    let renewal = repository.maintain(
        &ClientApiKeyId::new("key-lost").unwrap(),
        &ModelRequestId::new("req_lost").unwrap(),
        Default::default(),
        None,
        cancellation.clone(),
    );
    tokio::time::timeout(Duration::from_secs(2), cancellation.cancelled())
        .await
        .expect("lost admission cancels the request");
    assert!(namespace_keys(&mut connection, &namespace).await.is_empty());
    drop(renewal);
}

#[tokio::test]
async fn restore_rebuilds_lost_cache_without_overwriting_new_admission() {
    let Some((repository, mut connection, namespace)) = repository().await else {
        return;
    };
    let key_ref = "key-cache-recovery";
    let old = admission_request("request-before-crash", key_ref, Duration::from_secs(30));
    assert_eq!(
        repository
            .admit_client_request(&old)
            .await
            .expect("admit request before cache loss"),
        ClientAdmissionDecision::Granted
    );
    delete_namespace_keys(&mut connection, &namespace).await;

    let live = admission_request("request-after-crash", key_ref, Duration::from_secs(30));
    assert_eq!(
        repository
            .admit_client_request(&live)
            .await
            .expect("admit concurrent request after cache loss"),
        ClientAdmissionDecision::Granted
    );
    let redis_now = redis_now(&mut connection).await;
    let recovery = ClientAdmissionRestore {
        client_api_key_ref: key_ref.to_owned(),
        recent_requests: vec![
            recent_request(
                "request-before-crash",
                redis_now - chrono::Duration::seconds(2),
            ),
            recent_request(
                "request-after-crash",
                redis_now - chrono::Duration::seconds(1),
            ),
        ],
        running_requests: vec![
            running_request(
                "request-before-crash",
                redis_now + chrono::Duration::seconds(180),
            ),
            running_request(
                "request-after-crash",
                redis_now + chrono::Duration::seconds(30),
            ),
        ],
    };

    let restored = repository
        .restore_client_admission(&recovery)
        .await
        .expect("merge durable facts into live admission state");
    assert_eq!(
        restored,
        ClientAdmissionRestoreResult {
            restored_recent_requests: 1,
            restored_running_requests: 1,
        }
    );
    assert_eq!(
        repository
            .restore_client_admission(&recovery)
            .await
            .expect("repeat idempotent recovery"),
        ClientAdmissionRestoreResult {
            restored_recent_requests: 0,
            restored_running_requests: 0,
        }
    );

    let keys = namespace_keys(&mut connection, &namespace).await;
    assert_eq!(
        zcard(&mut connection, key_with_suffix(&keys, ":active")).await,
        2
    );
    assert_eq!(
        zcard(&mut connection, key_with_suffix(&keys, ":requests")).await,
        2
    );
    let active_ttl = pttl(&mut connection, key_with_suffix(&keys, ":active")).await;
    assert!((230_000..=245_000).contains(&active_ttl));

    let mut probe = admission_request("request-probe", key_ref, Duration::from_secs(30));
    probe.limits.requests_per_minute = 3;
    assert_eq!(
        repository
            .admit_client_request(&probe)
            .await
            .expect("enforce restored concurrency"),
        ClientAdmissionDecision::Rejected(ClientAdmissionRejection::ConcurrencyLimited)
    );
    assert!(
        repository
            .release_client_request(key_ref, "request-before-crash")
            .await
            .expect("release restored request by durable ID")
    );
    assert_eq!(
        repository
            .admit_client_request(&probe)
            .await
            .expect("reuse released restored slot within RPM limit"),
        ClientAdmissionDecision::Granted
    );
    assert!(
        repository
            .release_client_request(key_ref, "request-after-crash")
            .await
            .expect("release admission created during recovery")
    );
    let mut rate_probe = admission_request("request-rate-probe", key_ref, Duration::from_secs(30));
    rate_probe.limits.requests_per_minute = 3;
    assert_eq!(
        repository
            .admit_client_request(&rate_probe)
            .await
            .expect("enforce restored RPM without duplicate request facts"),
        ClientAdmissionDecision::Rejected(ClientAdmissionRejection::RateLimited)
    );

    repository
        .clear_client_admission(key_ref)
        .await
        .expect("clean client admission state");
}

#[tokio::test]
async fn restore_uses_redis_time_for_window_and_running_expiry_boundaries() {
    let Some((repository, mut connection, namespace)) = repository().await else {
        return;
    };
    let key_ref = "key-time-boundary";
    let redis_now = redis_now(&mut connection).await;
    let recovery = ClientAdmissionRestore {
        client_api_key_ref: key_ref.to_owned(),
        recent_requests: vec![
            recent_request(
                "request-at-cutoff",
                redis_now - chrono::Duration::seconds(60),
            ),
            recent_request(
                "request-inside-window",
                redis_now - chrono::Duration::seconds(59),
            ),
        ],
        running_requests: vec![
            running_request(
                "request-expired",
                redis_now - chrono::Duration::milliseconds(1),
            ),
            running_request("request-live", redis_now + chrono::Duration::seconds(180)),
        ],
    };

    assert_eq!(
        repository
            .restore_client_admission(&recovery)
            .await
            .expect("restore time-boundary facts"),
        ClientAdmissionRestoreResult {
            restored_recent_requests: 1,
            restored_running_requests: 1,
        }
    );
    let keys = namespace_keys(&mut connection, &namespace).await;
    let request_members = zmembers(&mut connection, key_with_suffix(&keys, ":requests")).await;
    assert_eq!(request_members, vec!["request-inside-window"]);
    let active_members = zmembers(&mut connection, key_with_suffix(&keys, ":active")).await;
    assert_eq!(active_members, vec!["request-live"]);
    let active_ttl = pttl(&mut connection, key_with_suffix(&keys, ":active")).await;
    assert!((230_000..=245_000).contains(&active_ttl));
    assert!(
        repository
            .release_client_request(key_ref, "request-live")
            .await
            .expect("release live recovered request")
    );

    repository
        .clear_client_admission(key_ref)
        .await
        .expect("clean time-boundary state");
}

#[tokio::test]
async fn restore_rejects_future_window_fact_without_partial_write() {
    let Some((repository, mut connection, namespace)) = repository().await else {
        return;
    };
    let redis_now = redis_now(&mut connection).await;
    let recovery = ClientAdmissionRestore {
        client_api_key_ref: "key-future-fact".to_owned(),
        recent_requests: vec![
            recent_request("request-valid", redis_now - chrono::Duration::seconds(1)),
            recent_request("request-future", redis_now + chrono::Duration::seconds(10)),
        ],
        running_requests: Vec::new(),
    };

    assert!(
        repository
            .restore_client_admission(&recovery)
            .await
            .is_err()
    );
    assert!(namespace_keys(&mut connection, &namespace).await.is_empty());
}

fn admission_request(
    model_request_id: &str,
    client_api_key_ref: &str,
    lease_ttl: Duration,
) -> ClientAdmissionRequest {
    ClientAdmissionRequest {
        allow_concurrency_acquire: true,
        queue_claim: Default::default(),
        model_request_id: model_request_id.to_owned(),
        client_api_key_ref: client_api_key_ref.to_owned(),
        lease_ttl,
        limits: ClientAdmissionLimits {
            max_concurrency: 2,
            requests_per_minute: 0,
        },
    }
}

fn recent_request(
    model_request_id: &str,
    started_at: DateTime<Utc>,
) -> ClientAdmissionRecentRequest {
    ClientAdmissionRecentRequest {
        model_request_id: model_request_id.to_owned(),
        started_at,
    }
}

fn running_request(
    model_request_id: &str,
    expires_at: DateTime<Utc>,
) -> ClientAdmissionRunningRequest {
    ClientAdmissionRunningRequest {
        model_request_id: model_request_id.to_owned(),
        expires_at,
    }
}

async fn repository() -> Option<(RedisClientAdmissionRepository, ConnectionManager, String)> {
    let redis_url = crate::support::test_env("CPR_TEST_REDIS_URL")?;
    let client = redis::Client::open(redis_url).expect("valid CPR_TEST_REDIS_URL");
    let connection = client
        .get_connection_manager()
        .await
        .expect("connect test Redis");
    let namespace = format!("gateway-store-admission-test-{}", Uuid::new_v4());
    let repository = RedisClientAdmissionRepository::new(connection.clone(), &namespace)
        .expect("valid test namespace");
    Some((repository, connection, namespace))
}

async fn shared_repository() -> Option<(RedisClientAdmissionRepository, ConnectionManager, String)>
{
    let (repo, mut redis, namespace) = repository().await?;
    let client =
        redis::Client::open(crate::support::test_env("CPR_TEST_REDIS_URL").unwrap()).unwrap();
    redis::cmd("SET")
        .arg(format!("{namespace}:coordination:v1"))
        .arg(1)
        .query_async::<()>(&mut redis)
        .await
        .unwrap();
    let repo = repo.with_cluster_instance(
        Some(&RedisClusterInstance::new("one", "1").unwrap()),
        &client,
    );
    Some((repo, redis, namespace))
}

async fn redis_now(connection: &mut ConnectionManager) -> DateTime<Utc> {
    let (seconds, microseconds) = redis::cmd("TIME")
        .query_async::<(i64, i64)>(connection)
        .await
        .expect("read Redis server time");
    DateTime::from_timestamp(
        seconds,
        u32::try_from(microseconds).expect("valid microseconds") * 1_000,
    )
    .expect("Redis time is representable")
}

async fn namespace_keys(connection: &mut ConnectionManager, namespace: &str) -> Vec<String> {
    redis::cmd("KEYS")
        .arg(format!("{namespace}:*"))
        .query_async(connection)
        .await
        .expect("list isolated admission keys")
}

async fn delete_namespace_keys(connection: &mut ConnectionManager, namespace: &str) {
    let keys = namespace_keys(connection, namespace).await;
    if !keys.is_empty() {
        redis::cmd("DEL")
            .arg(keys)
            .query_async::<i64>(connection)
            .await
            .expect("delete isolated admission keys");
    }
}

fn key_with_suffix<'a>(keys: &'a [String], suffix: &str) -> &'a str {
    keys.iter()
        .find(|key| key.ends_with(suffix))
        .expect("admission key with expected suffix")
}

async fn zcard(connection: &mut ConnectionManager, key: &str) -> u64 {
    redis::cmd("ZCARD")
        .arg(key)
        .query_async(connection)
        .await
        .expect("read admission cardinality")
}

async fn zmembers(connection: &mut ConnectionManager, key: &str) -> Vec<String> {
    redis::cmd("ZRANGE")
        .arg(key)
        .arg(0)
        .arg(-1)
        .query_async(connection)
        .await
        .expect("read admission members")
}

async fn pttl(connection: &mut ConnectionManager, key: &str) -> i64 {
    redis::cmd("PTTL")
        .arg(key)
        .query_async(connection)
        .await
        .expect("read admission TTL")
}

#[tokio::test]
async fn queued_admission_checks_rpm_without_consuming_it_or_overtaking_the_head() {
    let Some((repository, mut connection, namespace)) = repository().await else {
        return;
    };
    let mut request = admission_request("waiting", "key_queue", Duration::from_secs(30));
    request.limits.requests_per_minute = 1;
    request.allow_concurrency_acquire = false;
    for _ in 0..3 {
        assert_eq!(
            repository.admit_client_request(&request).await.unwrap(),
            ClientAdmissionDecision::Rejected(ClientAdmissionRejection::ConcurrencyLimited)
        );
    }
    assert!(namespace_keys(&mut connection, &namespace).await.is_empty());
    request.allow_concurrency_acquire = true;
    assert_eq!(
        repository.admit_client_request(&request).await.unwrap(),
        ClientAdmissionDecision::Granted
    );
    let mut later = request.clone();
    later.model_request_id = "later".to_owned();
    later.allow_concurrency_acquire = false;
    assert_eq!(
        repository.admit_client_request(&later).await.unwrap(),
        ClientAdmissionDecision::Rejected(ClientAdmissionRejection::RateLimited)
    );
    delete_namespace_keys(&mut connection, &namespace).await;
}

#[tokio::test]
async fn cluster_key_renewal_keeps_the_owner_and_fails_after_a_generation_change() {
    use std::sync::Arc;

    use gateway_core::{
        engine::{ModelRequestId, admission::ClientAdmissionPort},
        lifecycle::CancellationToken,
        policy::ClientApiKeyId,
    };
    use gateway_store::redis::BufferedClientAdmissionPort;
    let Some((repo, mut redis, namespace)) = repository().await else {
        return;
    };
    let client =
        redis::Client::open(crate::support::test_env("CPR_TEST_REDIS_URL").unwrap()).unwrap();
    let repo = repo.with_cluster_instance(
        Some(&RedisClusterInstance::new("one", "1").unwrap()),
        &client,
    );
    let marker = format!("{namespace}:coordination:v1");
    redis::cmd("SET")
        .arg(&marker)
        .arg(1)
        .query_async::<()>(&mut redis)
        .await
        .unwrap();
    let key = ClientApiKeyId::new("key-long").unwrap();
    let id = ModelRequestId::new("req_long").unwrap();
    let request = admission_request(id.as_str(), key.as_str(), Duration::from_secs(30));
    assert_eq!(
        repo.admit_client_request(&request).await.unwrap(),
        ClientAdmissionDecision::Granted
    );
    let keys = namespace_keys(&mut redis, &namespace).await;
    let active = key_with_suffix(&keys, ":active");
    let initial = pttl(&mut redis, active).await;
    let cancellation = CancellationToken::new();
    let (admissions, _writer) = BufferedClientAdmissionPort::new(
        Arc::new(repo.clone()),
        Arc::new(crate::RecordingDiagnostics::default()),
    );
    let renewal = admissions.maintain(
        &key,
        &id,
        Default::default(),
        Some(request.lease_ttl),
        cancellation.clone(),
    );
    tokio::task::yield_now().await;
    assert!(pttl(&mut redis, active).await <= initial);
    // 仅推进本机定时器，Redis 中的初始成员仍在有效期内
    tokio::time::pause();
    tokio::time::advance(request.lease_ttl / 3).await;
    tokio::time::resume();
    tokio::time::timeout(Duration::from_secs(2), async {
        while pttl(&mut redis, active).await <= initial {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the owner renews its existing member");
    drop(renewal);
    assert!(!cancellation.is_cancelled());
    assert_eq!(zmembers(&mut redis, active).await, ["one:req_long"]);
    assert_eq!(
        zmembers(&mut redis, key_with_suffix(&keys, ":requests")).await,
        ["req_long"]
    );

    redis::cmd("SET")
        .arg(&marker)
        .arg(2)
        .query_async::<()>(&mut redis)
        .await
        .unwrap();
    let _renewal = repo.maintain(&key, &id, Default::default(), None, cancellation.clone());
    tokio::time::timeout(Duration::from_secs(2), cancellation.cancelled())
        .await
        .expect("an obsolete owner must stop");
    assert!(
        !repo
            .release_client_request(key.as_str(), id.as_str())
            .await
            .unwrap()
    );
    assert_eq!(zmembers(&mut redis, active).await, ["one:req_long"]);
    delete_namespace_keys(&mut redis, &namespace).await;
}

#[tokio::test]
async fn cluster_key_queue_enforces_fifo_rpm_and_instance_ownership_at_admission() {
    use gateway_core::{
        concurrency::{
            CapacityWait, ConcurrencyQueuePolicy, ConcurrencyWaitBudget, QueueRejection,
        },
        engine::admission::ClientAdmissionPort,
        policy::ClientApiKeyId,
    };
    let Some((repo, mut redis, namespace)) = repository().await else {
        return;
    };
    let client =
        redis::Client::open(crate::support::test_env("CPR_TEST_REDIS_URL").unwrap()).unwrap();
    let marker = format!("{namespace}:coordination:v1");
    let first = repo.clone().with_cluster_instance(
        Some(&RedisClusterInstance::new("one", "1").unwrap()),
        &client,
    );
    let second = repo.with_cluster_instance(
        Some(&RedisClusterInstance::new("two", "1").unwrap()),
        &client,
    );
    let key = ClientApiKeyId::new("shared").unwrap();
    let keys = std::slice::from_ref(&key);
    let mut request = admission_request("running", key.as_str(), Duration::from_secs(30));
    request.limits.max_concurrency = 1;
    request.limits.requests_per_minute = 3;
    assert!(first.admit_client_request(&request).await.is_err());
    redis::cmd("SET")
        .arg(&marker)
        .arg(1)
        .query_async::<()>(&mut redis)
        .await
        .unwrap();
    assert_eq!(
        first.admit_client_request(&request).await.unwrap(),
        ClientAdmissionDecision::Granted
    );
    assert!(
        !second
            .release_client_request(key.as_str(), "running")
            .await
            .unwrap()
    );
    let rejected = ClientAdmissionDecision::Rejected(ClientAdmissionRejection::ConcurrencyLimited);
    request.model_request_id = "head".into();
    assert_eq!(
        second.admit_client_request(&request).await.unwrap(),
        rejected
    );
    let policy = ConcurrencyQueuePolicy {
        max_waiting: 2,
        timeout: Duration::from_secs(5),
    };
    let (q1, q2) = (first.admission_wait_queue(), second.admission_wait_queue());
    let (b1, b2, b3) = (
        ConcurrencyWaitBudget::default(),
        ConcurrencyWaitBudget::default(),
        ConcurrencyWaitBudget::default(),
    );
    let mut head = CapacityWait::new(&q2, policy, None, &b1);
    let mut tail = CapacityWait::new(&q1, policy, None, &b2).with_periodic_recheck(true);
    head.wait(keys).await.unwrap();
    redis::cmd("SET")
        .arg(&marker)
        .arg(2)
        .query_async::<()>(&mut redis)
        .await
        .unwrap();
    assert!(second.admit_client_request(&request).await.is_err());
    assert!(
        !first
            .release_client_request(key.as_str(), "running")
            .await
            .unwrap()
    );
    assert_eq!(tail.wait(keys).await, Err(QueueRejection::Unavailable));
    redis::cmd("SET")
        .arg(&marker)
        .arg(1)
        .query_async::<()>(&mut redis)
        .await
        .unwrap();
    tail.wait(keys).await.unwrap();
    assert!(!tail.can_try(&key));
    assert_eq!(
        CapacityWait::new(&q1, policy, None, &b3).wait(keys).await,
        Err(QueueRejection::Full)
    );
    assert!(
        first
            .release_client_request(key.as_str(), "running")
            .await
            .unwrap()
    );
    let mut later = request.clone();
    later.model_request_id = "tail".into();
    assert_eq!(first.admit_client_request(&later).await.unwrap(), rejected);
    later.queue_claim = tail.claim(&key);
    assert_eq!(first.admit_client_request(&later).await.unwrap(), rejected);
    request.queue_claim = head.claim(&key);
    assert!(first.admit_client_request(&request).await.is_err());
    assert_eq!(
        second.admit_client_request(&request).await.unwrap(),
        ClientAdmissionDecision::Granted
    );
    assert!(
        second
            .release_client_request(key.as_str(), "head")
            .await
            .unwrap()
    );
    tail.wait(keys).await.unwrap();
    assert!(tail.can_try(&key));
    assert_eq!(
        first.admit_client_request(&later).await.unwrap(),
        ClientAdmissionDecision::Granted
    );
    assert!(
        first
            .release_client_request(key.as_str(), "tail")
            .await
            .unwrap()
    );
    request.model_request_id = "fourth".into();
    request.queue_claim = Default::default();
    assert_eq!(
        second.admit_client_request(&request).await.unwrap(),
        ClientAdmissionDecision::Rejected(ClientAdmissionRejection::RateLimited)
    );
    assert!(
        second
            .restore_client_admission(&ClientAdmissionRestore {
                client_api_key_ref: key.as_str().to_owned(),
                recent_requests: vec![],
                running_requests: vec![]
            })
            .await
            .is_err()
    );
    delete_namespace_keys(&mut redis, &namespace).await;
}

#[tokio::test]
async fn shared_key_reserves_the_last_rpm_for_the_first_waiter_even_with_spare_slots() {
    use gateway_core::{
        concurrency::{CapacityWait, ConcurrencyQueuePolicy, ConcurrencyWaitBudget},
        engine::admission::ClientAdmissionPort,
        policy::ClientApiKeyId,
    };
    let Some((repo, mut redis, namespace)) = shared_repository().await else {
        return;
    };
    let key = ClientApiKeyId::new("rpm-burst").unwrap();
    let mut request = admission_request("first", key.as_str(), Duration::from_secs(30));
    request.limits.requests_per_minute = 3;
    for id in ["first", "second"] {
        request.model_request_id = id.to_owned();
        assert_eq!(
            repo.admit_client_request(&request).await.unwrap(),
            ClientAdmissionDecision::Granted
        );
    }
    let queue = repo.admission_wait_queue();
    let budget = ConcurrencyWaitBudget::default();
    let policy = ConcurrencyQueuePolicy {
        max_waiting: 1,
        timeout: Duration::from_secs(5),
    };
    let mut waiting = CapacityWait::new(&queue, policy, None, &budget);
    waiting.wait(std::slice::from_ref(&key)).await.unwrap();
    for id in ["first", "second"] {
        assert!(repo.release_client_request(key.as_str(), id).await.unwrap());
    }
    request.model_request_id = "new".into();
    assert_eq!(
        repo.admit_client_request(&request).await.unwrap(),
        ClientAdmissionDecision::Rejected(ClientAdmissionRejection::ConcurrencyLimited)
    );
    let mut head = request.clone();
    head.model_request_id = "head".into();
    head.queue_claim = waiting.claim(&key);
    assert_eq!(
        repo.admit_client_request(&head).await.unwrap(),
        ClientAdmissionDecision::Granted
    );
    waiting.acquired(&key);
    assert_eq!(
        repo.admit_client_request(&request).await.unwrap(),
        ClientAdmissionDecision::Rejected(ClientAdmissionRejection::RateLimited)
    );
    delete_namespace_keys(&mut redis, &namespace).await;
}

#[tokio::test]
async fn shared_key_renews_the_ticket_without_rewriting_queue_expiries_on_every_poll() {
    use gateway_core::{
        concurrency::{CapacityWait, ConcurrencyQueuePolicy, ConcurrencyWaitBudget},
        engine::admission::ClientAdmissionPort,
        policy::ClientApiKeyId,
    };
    use redis::AsyncCommands as _;

    let Some((repo, mut redis, namespace)) = shared_repository().await else {
        return;
    };
    let queue = repo.admission_wait_queue();
    let budget = ConcurrencyWaitBudget::default();
    let policy = ConcurrencyQueuePolicy {
        max_waiting: 1,
        timeout: Duration::from_secs(30),
    };
    let mut waiter = CapacityWait::new(&queue, policy, None, &budget);
    let keys = [ClientApiKeyId::new("renew").unwrap()];
    waiter.wait(&keys).await.unwrap();
    let containers: Vec<_> = namespace_keys(&mut redis, &namespace)
        .await
        .into_iter()
        .filter(|key| key.ends_with(":wait") || key.contains(":wait:"))
        .collect();
    let live = key_with_suffix(&containers, ":wait:live");
    let token = zmembers(&mut redis, live).await.pop().unwrap();
    let global = key_with_suffix(&containers, ":wait:client:live");
    let mut previous: i64 = redis.zscore(live, &token).await.unwrap();
    // 模拟经过不同的空闲时间，复核总会推进队位，只有剩余寿命较短时才更新整组键
    for remaining_ms in [7_500, 4_000] {
        for key in &containers {
            let changed: bool = redis.pexpire(key, remaining_ms).await.unwrap();
            assert!(changed);
        }
        waiter.wait(&keys).await.unwrap();
        let local_expiry: i64 = redis.zscore(live, &token).await.unwrap();
        let global_expiry: i64 = redis.zscore(global, &token).await.unwrap();
        assert_eq!(local_expiry, global_expiry);
        assert!(local_expiry > previous);
        previous = local_expiry;
        for key in &containers {
            let ttl = pttl(&mut redis, key).await;
            assert!(ttl > 5_000);
            if remaining_ms > 5_000 {
                assert!(ttl <= remaining_ms);
            }
        }
    }
    drop(waiter);
    delete_namespace_keys(&mut redis, &namespace).await;
}

#[tokio::test]
async fn shared_cancellation_only_notifies_the_newly_eligible_waiter_and_expiry_needs_no_message() {
    use futures::StreamExt;
    use gateway_core::{
        concurrency::{CapacityWait, ConcurrencyQueuePolicy, ConcurrencyWaitBudget},
        engine::admission::ClientAdmissionPort,
        policy::ClientApiKeyId,
    };

    let Some((repo, mut redis, namespace)) = shared_repository().await else {
        return;
    };
    let key = ClientApiKeyId::new("cancel-order").unwrap();
    let keys = std::slice::from_ref(&key);
    let mut request = admission_request("running", key.as_str(), Duration::from_secs(30));
    request.limits.max_concurrency = 3;
    assert_eq!(
        repo.admit_client_request(&request).await.unwrap(),
        ClientAdmissionDecision::Granted
    );
    let queue = repo.admission_wait_queue();
    let policy = ConcurrencyQueuePolicy {
        max_waiting: 6,
        timeout: Duration::from_secs(5),
    };
    let budgets = [(); 6].map(|()| ConcurrencyWaitBudget::default());
    let mut waiting = budgets
        .each_ref()
        .map(|budget| CapacityWait::new(&queue, policy, None, budget).with_periodic_recheck(true));
    futures::future::try_join_all(waiting.iter_mut().map(|wait| wait.wait(keys)))
        .await
        .unwrap();
    let mut tickets = waiting
        .into_iter()
        .map(|wait| (wait.claim(&key).token.unwrap(), wait))
        .collect::<std::collections::HashMap<_, _>>();
    let containers = namespace_keys(&mut redis, &namespace).await;
    let order = key_with_suffix(&containers, ":wait");
    let tokens = zmembers(&mut redis, order).await;
    let client =
        redis::Client::open(crate::support::test_env("CPR_TEST_REDIS_URL").unwrap()).unwrap();
    let mut sub = client.get_async_pubsub().await.unwrap();
    sub.subscribe(format!("{namespace}:wait:client:notify"))
        .await
        .unwrap();
    let mut messages = sub.into_on_message();
    // 仅前两位有资格，取消后排和队尾不应唤醒已有资格的第二位
    drop(tickets.remove(&tokens[3]).unwrap());
    drop(tickets.remove(&tokens[5]).unwrap());
    tokio::time::timeout(Duration::from_secs(1), async {
        while zcard(&mut redis, order).await != 4 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    drop(tickets.remove(&tokens[0]).unwrap());
    let message = tokio::time::timeout(Duration::from_secs(1), messages.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(message.get_payload_bytes(), tokens[2].as_bytes());

    // 运行槽自然到期没有发布通知，最后一位仍可按周期取得第三个名额
    let last = tickets.get_mut(&tokens[4]).unwrap();
    assert!(!last.can_try(&key));
    redis::cmd("PEXPIRE")
        .arg(key_with_suffix(&containers, ":active"))
        .arg(0)
        .query_async::<()>(&mut redis)
        .await
        .unwrap();
    last.wait(keys).await.unwrap();
    assert!(last.can_try(&key));
    drop(tickets);
    delete_namespace_keys(&mut redis, &namespace).await;
}

#[tokio::test]
async fn shared_key_queue_cancellation_and_expired_tokens_cannot_take_a_slot() {
    use gateway_core::{
        concurrency::{CapacityWait, ConcurrencyQueuePolicy, ConcurrencyWaitBudget},
        engine::admission::ClientAdmissionPort,
        policy::ClientApiKeyId,
    };
    let Some((repo, mut redis, namespace)) = repository().await else {
        return;
    };
    let client =
        redis::Client::open(crate::support::test_env("CPR_TEST_REDIS_URL").unwrap()).unwrap();
    redis::cmd("SET")
        .arg(format!("{namespace}:coordination:v1"))
        .arg(1)
        .query_async::<()>(&mut redis)
        .await
        .unwrap();
    let first = repo.clone().with_cluster_instance(
        Some(&RedisClusterInstance::new("one", "1").unwrap()),
        &client,
    );
    let second = repo.with_cluster_instance(
        Some(&RedisClusterInstance::new("two", "1").unwrap()),
        &client,
    );
    let queue = first.admission_wait_queue();
    let key = ClientApiKeyId::new("cancel").unwrap();
    for cancel in [true, false] {
        let policy = ConcurrencyQueuePolicy {
            max_waiting: 1,
            timeout: if cancel {
                Duration::from_secs(3)
            } else {
                Duration::from_millis(120)
            },
        };
        let budget = ConcurrencyWaitBudget::default();
        let mut waiter = CapacityWait::new(&queue, policy, None, &budget);
        waiter.wait(std::slice::from_ref(&key)).await.unwrap();
        let mut stale = admission_request("stale", key.as_str(), Duration::from_secs(30));
        stale.queue_claim = waiter.claim(&key);
        if cancel {
            drop(waiter);
        } else {
            tokio::time::sleep(Duration::from_millis(150)).await;
            assert_eq!(
                second
                    .admission_wait_queue()
                    .depths(std::slice::from_ref(&key))
                    .await
                    .unwrap(),
                [0]
            );
        }
        let request = admission_request(
            if cancel { "other" } else { "another" },
            key.as_str(),
            Duration::from_secs(30),
        );
        tokio::time::timeout(Duration::from_secs(1), async {
            while second.admit_client_request(&request).await.unwrap()
                != ClientAdmissionDecision::Granted
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            first.admit_client_request(&stale).await.unwrap(),
            ClientAdmissionDecision::Rejected(ClientAdmissionRejection::ConcurrencyLimited)
        );
        assert!(
            second
                .release_client_request(key.as_str(), &request.model_request_id)
                .await
                .unwrap()
        );
    }
    delete_namespace_keys(&mut redis, &namespace).await;
}

#[tokio::test]
async fn cluster_key_does_not_apply_a_stale_unlimited_policy_after_a_lower_limit_is_seen() {
    use std::num::NonZeroU64;

    let Some((repo, mut redis, namespace)) = repository().await else {
        return;
    };
    let client =
        redis::Client::open(crate::support::test_env("CPR_TEST_REDIS_URL").unwrap()).unwrap();
    redis::cmd("SET")
        .arg(format!("{namespace}:coordination:v1"))
        .arg(1)
        .query_async::<()>(&mut redis)
        .await
        .unwrap();
    let one = repo.clone().with_cluster_instance(
        Some(&RedisClusterInstance::new("one", "1").unwrap()),
        &client,
    );
    let two = repo.with_cluster_instance(
        Some(&RedisClusterInstance::new("two", "1").unwrap()),
        &client,
    );
    let mut current = admission_request("active", "key", Duration::from_secs(30));
    current.limits.max_concurrency = 1;
    current.queue_claim.revision = Some(NonZeroU64::new(10).unwrap());
    assert_eq!(
        one.admit_client_request(&current).await.unwrap(),
        ClientAdmissionDecision::Granted
    );
    let mut stale = admission_request("late", "key", Duration::from_secs(30));
    stale.limits.max_concurrency = 0;
    stale.queue_claim.revision = Some(NonZeroU64::new(9).unwrap());
    assert!(two.admit_client_request(&stale).await.is_err());
    assert!(one.clear_client_admission("key").await.is_err());
    current.model_request_id = "new".into();
    assert_eq!(
        two.admit_client_request(&current).await.unwrap(),
        ClientAdmissionDecision::Rejected(ClientAdmissionRejection::ConcurrencyLimited)
    );
    assert!(one.release_client_request("key", "active").await.unwrap());
    assert_eq!(
        two.admit_client_request(&current).await.unwrap(),
        ClientAdmissionDecision::Granted
    );
    delete_namespace_keys(&mut redis, &namespace).await;
}
