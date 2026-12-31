//! 跨实例竞争共享账号名额，校验优先级、保留池和排队次序

use std::time::{Duration, Instant};

use gateway_admin::{model::observability::QueueCounts, ports::store::QueueStore};
use gateway_core::{
    account::ProviderAccountId,
    concurrency::{
        CapacityWait, ConcurrencyQueuePolicy, ConcurrencyWaitBudget, QueueRejection, WaitPriority,
    },
    provider_ports::ProviderConcurrencyPool,
};
use gateway_store::redis::{
    CredentialBoundedLeaseAcquisition, CredentialLeaseRepository, CredentialLeaseRequest,
    CredentialLeaseScope, RedisClusterInstance, RedisCredentialLeaseRepository,
};
use redis::aio::ConnectionManager;

use super::{acquired, repository, scheduling_request};

async fn cluster() -> Option<(
    [RedisCredentialLeaseRepository; 3],
    ConnectionManager,
    String,
)> {
    let (repo, mut connection, namespace) = repository().await?;
    let client = redis::Client::open(crate::support::test_env("CPR_TEST_REDIS_URL")?).unwrap();
    redis::cmd("SET")
        .arg(format!("{namespace}:coordination:v1"))
        .arg(1)
        .query_async::<()>(&mut connection)
        .await
        .unwrap();
    Some((
        ["one", "two", "three"].map(|instance| {
            repo.clone().with_cluster_instance(
                Some(&RedisClusterInstance::new(instance, "1").unwrap()),
                &client,
            )
        }),
        connection,
        namespace,
    ))
}

async fn cleanup(connection: &mut ConnectionManager, namespace: &str) {
    let keys = redis::cmd("KEYS")
        .arg(format!("{namespace}:*"))
        .query_async::<Vec<String>>(connection)
        .await
        .unwrap();
    if !keys.is_empty() {
        redis::cmd("DEL")
            .arg(keys)
            .query_async::<i64>(connection)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn account_rpm_is_atomic_across_gateways_and_independent_of_active_slots() {
    let Some((nodes, mut redis, namespace)) = cluster().await else {
        return;
    };
    let mut request = scheduling_request("acct_rpm", "worker", 0);
    request.rpm_limit = 4;
    let attempts = futures::future::join_all(
        (0..18).map(|i| nodes[i % nodes.len()].try_acquire_bounded_lease(&request)),
    )
    .await;
    let mut granted = 0;
    for result in attempts {
        match result.unwrap() {
            CredentialBoundedLeaseAcquisition::Acquired(lease) => {
                granted += 1;
                lease.release().await.unwrap();
            }
            CredentialBoundedLeaseAcquisition::Busy { retry_after } => {
                assert!(
                    retry_after
                        .is_some_and(|delay| !delay.is_zero() && delay <= Duration::from_secs(60))
                );
            }
        }
    }
    assert_eq!(granted, 4);

    request.scope = CredentialLeaseScope::ProviderAccountReserved;
    request.max_concurrent = 1;
    request.rpm_limit = 2;
    assert!(matches!(
        nodes[1].try_acquire_bounded_lease(&request).await.unwrap(),
        CredentialBoundedLeaseAcquisition::Busy {
            retry_after: Some(_)
        }
    ));
    request.resource_id = "acct_other".to_owned();
    acquired(nodes[2].try_acquire_bounded_lease(&request).await.unwrap())
        .release()
        .await
        .unwrap();
    cleanup(&mut redis, &namespace).await;
}

#[tokio::test]
async fn shared_queue_orders_guardian_and_scores_global_depths_independently_of_reserved_capacity()
{
    let Some(([one, two, three], mut redis, namespace)) = cluster().await else {
        return;
    };
    let account = ProviderAccountId::new("acct_shared").unwrap();
    let other = ProviderAccountId::new("acct_other").unwrap();
    let policy = ConcurrencyQueuePolicy {
        max_waiting: 1,
        timeout: Duration::from_secs(5),
    };
    let (b1, b2, b3) = (
        ConcurrencyWaitBudget::default(),
        ConcurrencyWaitBudget::default(),
        ConcurrencyWaitBudget::default(),
    );
    let q1 = one.wait_queue(ProviderConcurrencyPool::Shared);
    let q2 = two.wait_queue(ProviderConcurrencyPool::Shared);
    let q3 = three.wait_queue(ProviderConcurrencyPool::Shared);
    let mut ordinary = CapacityWait::new(&q1, policy, None, &b1);
    let mut guardian = CapacityWait::new(&q2, policy, None, &b2).with_priority(WaitPriority::High);
    let mut ranked = CapacityWait::new(
        &q3,
        ConcurrencyQueuePolicy {
            max_waiting: 2,
            ..policy
        },
        None,
        &b3,
    );
    let keys = std::slice::from_ref(&account);
    ordinary.wait(keys).await.unwrap();
    ranked
        .wait(&[account.clone(), other.clone()])
        .await
        .unwrap();
    assert_eq!(ranked.queued_key(), Some(&other));
    guardian.wait(keys).await.unwrap();
    let queues = super::queue_store(&three, redis.clone(), &namespace);
    let counts = queues
        .accounts(
            &[other.clone(), account.clone()],
            ProviderConcurrencyPool::Shared,
        )
        .await;
    assert_eq!(counts[0].waiting, Some(1));
    assert_eq!(counts[1].waiting, Some(2));
    let mut normal = scheduling_request(account.as_str(), "one", 1);
    normal.queue_claim = ordinary.claim(&account);
    // 本地曾读到的队首已被高优先级请求替换
    assert!(matches!(
        one.try_acquire_bounded_lease(&normal).await.unwrap(),
        CredentialBoundedLeaseAcquisition::Busy { .. }
    ));
    let mut protected = scheduling_request(account.as_str(), "two", 1);
    protected.scope = CredentialLeaseScope::ProviderAccountReserved;
    let reserved = acquired(two.try_acquire_bounded_lease(&protected).await.unwrap());
    assert_eq!(
        queues
            .accounts(keys, ProviderConcurrencyPool::Reserved)
            .await,
        [QueueCounts {
            waiting: Some(0),
            in_flight: Some(1)
        }]
    );
    let mut high = scheduling_request(account.as_str(), "two", 1);
    high.queue_claim = guardian.claim(&account);
    let held = acquired(two.try_acquire_bounded_lease(&high).await.unwrap());
    assert!(matches!(
        one.try_acquire_bounded_lease(&normal).await.unwrap(),
        CredentialBoundedLeaseAcquisition::Busy { .. }
    ));
    held.release().await.unwrap();
    let fresh = scheduling_request(account.as_str(), "three", 1);
    assert!(matches!(
        three.try_acquire_bounded_lease(&fresh).await.unwrap(),
        CredentialBoundedLeaseAcquisition::Busy { .. }
    ));
    let last = acquired(one.try_acquire_bounded_lease(&normal).await.unwrap());
    last.release().await.unwrap();
    reserved.release().await.unwrap();
    redis::cmd("DEL")
        .arg(format!("{namespace}:coordination:v1"))
        .query_async::<()>(&mut redis)
        .await
        .unwrap();
    assert!(three.try_acquire_bounded_lease(&fresh).await.is_err());
    cleanup(&mut redis, &namespace).await;
}

#[tokio::test]
async fn delay_expiry_rechecks_other_accounts_without_bypassing_the_shared_queue() {
    let Some(([one, two, _], mut redis, namespace)) = cluster().await else {
        return;
    };
    let accounts =
        ["acct_queued", "acct_alternative"].map(|id| ProviderAccountId::new(id).unwrap());
    let policy = ConcurrencyQueuePolicy {
        max_waiting: 2,
        timeout: Duration::from_secs(5),
    };
    let q1 = one.wait_queue(ProviderConcurrencyPool::Shared);
    let q2 = two.wait_queue(ProviderConcurrencyPool::Shared);
    let b1 = ConcurrencyWaitBudget::default();
    let b2 = ConcurrencyWaitBudget::default();
    let mut head = CapacityWait::new(&q1, policy, None, &b1);
    let mut next = CapacityWait::new(&q2, policy, None, &b2).with_periodic_recheck(true);
    head.wait(&accounts[..1]).await.unwrap();
    next.recheck_by(Some(Instant::now()));
    next.wait(&accounts[..1]).await.unwrap();
    let [a, b] = &accounts;
    let mut request = scheduling_request(a.as_str(), "two", 1);
    request.queue_claim = next.claim(a);
    assert_eq!(q1.depths(&accounts).await.unwrap(), [2, 0]);

    // 订阅就绪也可能唤醒等待者，仍须在非队首的 500 ms 复查周期前等到 B 到期
    let ready = Instant::now() + Duration::from_millis(20);
    tokio::time::timeout(Duration::from_millis(400), async {
        loop {
            next.recheck_by(Some(ready));
            next.wait(&accounts).await.unwrap();
            if Instant::now() >= ready {
                break;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(next.queued_key(), Some(a));
    assert_eq!(next.claim(a), request.queue_claim);
    assert!(!next.can_try(a));
    assert!(next.can_try(b));
    assert!(matches!(
        two.try_acquire_bounded_lease(&request).await.unwrap(),
        CredentialBoundedLeaseAcquisition::Busy { .. }
    ));
    let mut alternative = scheduling_request(b.as_str(), "two", 1);
    alternative.queue_claim = next.claim(b);
    let second = acquired(two.try_acquire_bounded_lease(&alternative).await.unwrap());
    next.acquired(b);
    tokio::time::timeout(Duration::from_secs(2), async {
        while q1.depths(&accounts).await.unwrap() != [1, 0] {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("分流到 B 后应只保留 A 的在先队位");

    let mut first = scheduling_request(a.as_str(), "one", 1);
    first.queue_claim = head.claim(a);
    let original = acquired(one.try_acquire_bounded_lease(&first).await.unwrap());
    head.acquired(a);
    assert_eq!(q2.depths(&accounts).await.unwrap(), [0, 0]);
    assert!(original.release().await.unwrap());
    assert!(second.release().await.unwrap());
    cleanup(&mut redis, &namespace).await;
}

#[tokio::test]
async fn full_account_queue_falls_back_to_the_next_ranked_candidate() {
    let Some(([one, two, _], mut redis, namespace)) = cluster().await else {
        return;
    };
    let accounts = ["acct_full", "acct_free"].map(|id| ProviderAccountId::new(id).unwrap());
    let policy = ConcurrencyQueuePolicy {
        max_waiting: 1,
        timeout: Duration::from_secs(5),
    };
    let q1 = one.wait_queue(ProviderConcurrencyPool::Shared);
    let q2 = two.wait_queue(ProviderConcurrencyPool::Shared);
    let b1 = ConcurrencyWaitBudget::default();
    let b2 = ConcurrencyWaitBudget::default();
    let mut head = CapacityWait::new(&q1, policy, None, &b1);
    let mut next = CapacityWait::new(&q2, policy, None, &b2);
    head.wait(&accounts[..1]).await.unwrap();
    // 优先尝试已有一个等待者的账号，不能把单账号已满当成总队位已满
    next.wait_with_priority(&accounts, |_, depth| depth as f64)
        .await
        .unwrap();
    assert_eq!(next.queued_key(), Some(&accounts[1]));
    cleanup(&mut redis, &namespace).await;
}

#[tokio::test]
async fn full_wait_pool_stops_at_first_candidate_but_allows_free_slots_and_reserved_waiters() {
    let Some(([one, two, _], mut redis, namespace)) = cluster().await else {
        return;
    };
    let accounts = ["acct_first", "acct_newer"].map(|id| ProviderAccountId::new(id).unwrap());
    // 第二个候选已切到较新版本，继续尝试它会将队满错误变成版本拒绝
    let mut newer = scheduling_request(accounts[1].as_str(), "one", 1);
    newer.queue_claim.revision = std::num::NonZeroU64::new(1);
    let held = acquired(one.try_acquire_bounded_lease(&newer).await.unwrap());
    let mut fill = redis::cmd("ZADD");
    fill.arg(format!("{namespace}:wait:account:live"));
    for index in 0..1024 {
        fill.arg("+inf").arg(index);
    }
    fill.query_async::<()>(&mut redis).await.unwrap();

    let policy = ConcurrencyQueuePolicy {
        max_waiting: 1,
        timeout: Duration::from_secs(5),
    };
    let shared = two.wait_queue(ProviderConcurrencyPool::Shared);
    for priority in [WaitPriority::Normal, WaitPriority::High] {
        let budget = ConcurrencyWaitBudget::default();
        let mut wait = CapacityWait::new(&shared, policy, None, &budget).with_priority(priority);
        assert_eq!(wait.wait(&accounts).await, Err(QueueRejection::Full));
        assert!(wait.queued_key().is_none());
        assert_eq!(
            wait.wait(&accounts[1..]).await,
            Err(QueueRejection::Unavailable)
        );
    }
    let fresh = scheduling_request(accounts[0].as_str(), "two", 1);
    let admitted = acquired(two.try_acquire_bounded_lease(&fresh).await.unwrap());
    let reserved = two.wait_queue(ProviderConcurrencyPool::Reserved);
    let budget = ConcurrencyWaitBudget::default();
    let mut wait = CapacityWait::new(&reserved, policy, None, &budget);
    wait.wait(&accounts[..1]).await.unwrap();
    assert_eq!(wait.queued_key(), Some(&accounts[0]));
    held.release().await.unwrap();
    admitted.release().await.unwrap();
    cleanup(&mut redis, &namespace).await;
}

#[tokio::test]
async fn simultaneous_releases_reserve_one_slot_per_waiter_and_allow_only_surplus_traffic() {
    let Some(([one, two, three], mut redis, namespace)) = cluster().await else {
        return;
    };
    let account = ProviderAccountId::new("acct_burst").unwrap();
    let keys = std::slice::from_ref(&account);
    let fresh = scheduling_request(account.as_str(), "three", 3);
    let a = acquired(three.try_acquire_bounded_lease(&fresh).await.unwrap());
    let b = acquired(three.try_acquire_bounded_lease(&fresh).await.unwrap());
    let c = acquired(three.try_acquire_bounded_lease(&fresh).await.unwrap());
    let policy = ConcurrencyQueuePolicy {
        max_waiting: 2,
        timeout: Duration::from_secs(5),
    };
    let q1 = one.wait_queue(ProviderConcurrencyPool::Shared);
    let q2 = two.wait_queue(ProviderConcurrencyPool::Shared);
    let (b1, b2) = (
        ConcurrencyWaitBudget::default(),
        ConcurrencyWaitBudget::default(),
    );
    let mut head = CapacityWait::new(&q1, policy, None, &b1);
    let mut tail = CapacityWait::new(&q2, policy, None, &b2).with_periodic_recheck(true);
    head.wait(keys).await.unwrap();
    tail.wait(keys).await.unwrap();
    assert!(!tail.can_try(&account));
    let mut first = scheduling_request(account.as_str(), "one", 3);
    first.queue_claim = head.claim(&account);
    let mut second = scheduling_request(account.as_str(), "two", 3);
    second.queue_claim = tail.claim(&account);

    // 仅释放一个时，即使绕开选号直接申请，第二个等待者也拿不到名额
    a.release().await.unwrap();
    assert!(matches!(
        two.try_acquire_bounded_lease(&second).await.unwrap(),
        CredentialBoundedLeaseAcquisition::Busy { .. }
    ));
    b.release().await.unwrap();
    tail.wait(keys).await.unwrap();
    assert!(tail.can_try(&account));
    assert!(matches!(
        three.try_acquire_bounded_lease(&fresh).await.unwrap(),
        CredentialBoundedLeaseAcquisition::Busy { .. }
    ));

    // 第三个空位可以立即使用，前两个等待者即使倒序完成复核也各有名额
    c.release().await.unwrap();
    let surplus = acquired(three.try_acquire_bounded_lease(&fresh).await.unwrap());
    let later = acquired(two.try_acquire_bounded_lease(&second).await.unwrap());
    tail.acquired(&account);
    assert!(matches!(
        three.try_acquire_bounded_lease(&fresh).await.unwrap(),
        CredentialBoundedLeaseAcquisition::Busy { .. }
    ));
    let earlier = acquired(one.try_acquire_bounded_lease(&first).await.unwrap());
    head.acquired(&account);
    for held in [surplus, later, earlier] {
        held.release().await.unwrap();
    }
    cleanup(&mut redis, &namespace).await;
}

#[tokio::test]
async fn twelve_competitors_on_three_gateways_share_four_slots_and_ten_wait_positions() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let Some((instances, mut redis, namespace)) = cluster().await else {
        return;
    };
    let active = AtomicUsize::new(0);
    let peak = AtomicUsize::new(0);
    let barrier = tokio::sync::Barrier::new(4);
    let mut tasks = Vec::new();
    for index in 0..12 {
        let instance = &instances[index % instances.len()];
        let (active, peak, barrier) = (&active, &peak, &barrier);
        tasks.push(async move {
            let account = ProviderAccountId::new("acct_race").unwrap();
            let mut request = scheduling_request(account.as_str(), &format!("worker-{index}"), 4);
            let queue = instance.wait_queue(ProviderConcurrencyPool::Shared);
            let policy = ConcurrencyQueuePolicy {
                max_waiting: 10,
                timeout: Duration::from_secs(5),
            };
            let budget = ConcurrencyWaitBudget::default();
            let mut waiting = CapacityWait::new(&queue, policy, None, &budget);
            loop {
                request.queue_claim = waiting.claim(&account);
                match instance.try_acquire_bounded_lease(&request).await.unwrap() {
                    CredentialBoundedLeaseAcquisition::Acquired(guard) => {
                        waiting.acquired(&account);
                        let count = active.fetch_add(1, Ordering::SeqCst) + 1;
                        peak.fetch_max(count, Ordering::SeqCst);
                        assert!(count <= 4);
                        barrier.wait().await;
                        active.fetch_sub(1, Ordering::SeqCst);
                        guard.release().await.unwrap();
                        break;
                    }
                    CredentialBoundedLeaseAcquisition::Busy { .. } => {
                        waiting.wait(std::slice::from_ref(&account)).await.unwrap();
                    }
                }
            }
        });
    }
    tokio::time::timeout(Duration::from_secs(8), futures::future::join_all(tasks))
        .await
        .unwrap();
    assert_eq!(peak.load(Ordering::SeqCst), 4);
    assert_eq!(
        redis::cmd("ZCARD")
            .arg(format!("{namespace}:wait:account:live"))
            .query_async::<usize>(&mut redis)
            .await
            .unwrap(),
        0
    );
    cleanup(&mut redis, &namespace).await;
}

#[tokio::test]
async fn lowering_capacity_preserves_holders_and_refuses_late_old_policy_even_above_lua_precision()
{
    use std::num::NonZeroU64;
    let Some(([one, two, _], mut redis, namespace)) = cluster().await else {
        return;
    };
    let mut old = scheduling_request("acct_lowered", "one", 4);
    old.queue_claim.revision = Some(NonZeroU64::new(1 << 53).unwrap());
    let first = acquired(one.try_acquire_bounded_lease(&old).await.unwrap());
    let second = acquired(one.try_acquire_bounded_lease(&old).await.unwrap());
    let mut current = scheduling_request("acct_lowered", "two", 1);
    current.queue_claim.revision = Some(NonZeroU64::new((1 << 53) + 1).unwrap());
    assert!(matches!(
        two.try_acquire_bounded_lease(&current).await.unwrap(),
        CredentialBoundedLeaseAcquisition::Busy { .. }
    ));
    assert!(one.try_acquire_bounded_lease(&old).await.is_err());
    assert!(first.release().await.unwrap());
    assert!(matches!(
        two.try_acquire_bounded_lease(&current).await.unwrap(),
        CredentialBoundedLeaseAcquisition::Busy { .. }
    ));
    assert!(second.release().await.unwrap());
    let last = acquired(two.try_acquire_bounded_lease(&current).await.unwrap());
    last.release().await.unwrap();
    cleanup(&mut redis, &namespace).await;
}

#[tokio::test]
async fn existing_account_and_worker_leases_cannot_move_to_a_different_generation() {
    let Some(([owner, peer, _], mut redis, namespace)) = cluster().await else {
        return;
    };
    let marker = format!("{namespace}:coordination:v1");
    for scope in [
        CredentialLeaseScope::ProviderAccount,
        CredentialLeaseScope::ProviderTask,
        CredentialLeaseScope::QuotaRefresh,
    ] {
        let request = CredentialLeaseRequest {
            scope,
            resource_id: "shared".into(),
            owner_id: "one".into(),
            ttl: Duration::from_secs(30),
        };
        let grant = owner
            .acquire_credential_lease(&request)
            .await
            .unwrap()
            .unwrap();
        redis::cmd("SET")
            .arg(&marker)
            .arg(2)
            .query_async::<()>(&mut redis)
            .await
            .unwrap();
        assert!(
            owner
                .renew_credential_lease(&request, &grant)
                .await
                .unwrap()
                .is_none()
        );
        assert!(peer.acquire_credential_lease(&request).await.is_err());
        assert!(
            !owner
                .release_credential_lease(&request, &grant)
                .await
                .unwrap()
        );
        redis::cmd("SET")
            .arg(&marker)
            .arg(1)
            .query_async::<()>(&mut redis)
            .await
            .unwrap();
        assert!(
            owner
                .release_credential_lease(&request, &grant)
                .await
                .unwrap()
        );
    }
    cleanup(&mut redis, &namespace).await;
}
